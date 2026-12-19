//! Section 5 regressions across operational transactions and published plans.

mod common;

use std::fs::File;
use std::time::Duration;

use anyhow::{Context, Result};
use common::allocation::{Demand, Supply};
use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::{NormalizedResult, normalize};
use mrp_core::{
    AllocationKind, DemandRef, ExtKey, PlanningResult, PlanningSnapshot, SupplyKind, SupplyRef,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_mrp::ops::{Consumption, PostBuild, ReceivePoLine, post_build, receive_po_line};
use wamn_mrp::persist::load_run;
use wamn_mrp::run::extract_for_run;
use wamn_mrp::{
    ConvertOptions, ExtractOptions, RunKind, RunOptions, RunStatus, accept_proposal,
    convert_commitment, run, snapshot_file,
};
use wamn_mrp::{PublishOutcome, admit, persist, publish};

fn options() -> RunOptions {
    RunOptions {
        kind: RunKind::Authoritative,
        extract: ExtractOptions::new(snapshot_at()),
        snapshot_uri: None,
    }
}

struct Published {
    id: Uuid,
    snapshot: PlanningSnapshot,
    result: PlanningResult,
}

// Inspect the exact inputs of the published run alongside its durable output.
async fn published(pool: &PgPool) -> Result<Published> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("snapshot.json");
    let mut opts = options();
    opts.snapshot_uri = Some(path.to_str().context("non-UTF-8 snapshot path")?.to_owned());
    let outcome = run(pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    Ok(Published {
        id: outcome.run_id,
        snapshot: snapshot_file::read(File::open(path)?)?.snapshot,
        result: load_run(pool, outcome.run_id).await?,
    })
}

async fn proposal(pool: &PgPool, run_id: Uuid, item: Uuid) -> Result<Uuid> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2",
    )
    .bind(run_id)
    .bind(item)
    .fetch_all(pool)
    .await?;
    assert_eq!(ids.len(), 1);
    Ok(ids[0])
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

fn external(kind: SupplyKind, id: Uuid) -> SupplyRef {
    SupplyRef::External { kind, id: key(id) }
}

fn check_sale(
    result: &PlanningResult,
    sale: Uuid,
    expected: &[(SupplyRef, i32, Option<Uuid>)],
) -> Result<()> {
    let req = result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .context("expected one sales requirement")?;
    let pegs: Vec<_> = result.pegs(req.id).collect();
    assert_eq!(pegs.len(), expected.len());
    for (supply, qty, lock) in expected {
        let kind = if lock.is_some() {
            AllocationKind::Hard
        } else {
            AllocationKind::Soft
        };
        assert!(
            pegs.iter().any(|p| &p.supply == supply
                && p.pegged_qty == Decimal::from(*qty)
                && p.allocation_kind == kind
                && p.allocation_line_id == lock.map(key)),
            "expected {supply:?} x {qty} with lock {lock:?}, got {pegs:?}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_09_partial_build_retains_only_open_receipts_and_inputs(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let stock = f.stock("motors", motor, 20).await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.component(bom, 1, motor, 2, 0).await?;
    f.make(pump, bom, 3).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 10, 0, 3)
        .await?;
    let first = published(&pool).await?;
    let lot = proposal(&pool, first.id, pump).await?;
    let commitment = accept_proposal(&pool, lot).await?;
    assert_eq!(commitment.quantity, Decimal::TEN);
    let opts = ConvertOptions::default();
    let job = convert_commitment(&pool, commitment.id, &opts).await?;
    assert!(job.created);
    let input: Uuid = sqlx::query_scalar(
        "SELECT l.id FROM work_order_operation_line l
         JOIN work_order_operation o ON o.id = l.work_order_operation_id
         WHERE o.work_order_id = $1",
    )
    .bind(job.order_id)
    .fetch_one(&pool)
    .await?;
    post_build(
        &pool,
        PostBuild {
            work_order_id: job.order_id,
            completed_quantity: 3.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: at(0),
            consumptions: vec![Consumption {
                input_line_id: input,
                inventory_id: stock,
                quantity: 6.into(),
                uom_id: f.uom,
            }],
        },
    )
    .await?;
    let retry = convert_commitment(&pool, commitment.id, &opts).await?;
    assert!(!retry.created);
    assert_eq!(retry.order_id, job.order_id);

    let mut previous = None;
    for _ in 0..2 {
        let Published {
            snapshot, result, ..
        } = published(&pool).await?;
        assert_eq!(snapshot.supplies.len(), 1);
        let receipt = &snapshot.supplies[0];
        assert_eq!(receipt.kind, SupplyKind::WorkOrder);
        assert_eq!(receipt.id, key(job.order_id));
        assert_eq!(receipt.node.item_id, key(pump));
        assert_eq!(receipt.remaining_qty, 7.into());
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.requirements.len(), 2);
        let need = result
            .requirement(&DemandRef::WorkOrderOperationLine(key(input)))
            .context("remaining motor requirement")?;
        assert_eq!(need.node.item_id, key(motor));
        assert_eq!(need.required_qty, 14.into());
        assert_eq!(need.covered_on_time_qty, 14.into());
        check_sale(
            &result,
            sale,
            &[
                (
                    SupplyRef::AggregatedInventory(receipt.node.clone()),
                    3,
                    None,
                ),
                (external(SupplyKind::WorkOrder, job.order_id), 7, None),
            ],
        )?;
        if let Some(before) = previous {
            assert_eq!(before, result);
        }
        previous = Some(result);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_receipt_rolls_reserved_pieces_before_free_stock(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let po = f.purchase_order("po").await?;
    let so = f.sales_order("sale").await?;
    let locks = f.allocation("locks").await?;
    // Use all unreserved stock and inbound supply on a separate sale.
    for (num, ordered, reserved, received, unit, free, inbound) in
        [(1, 100, 30, 40, f.uom, 10, 60), (2, 12, 8, 1, f.case, 4, 0)]
    {
        let item = f.item(&format!("part-{num}")).await?;
        f.buy(item, 1).await?;
        let line = f.purchase_line(po, num, item, ordered, 0, 2).await?;
        let sale = f.sales_line(so, num, item, reserved, 0, 4).await?;
        let other = f
            .sales_line(so, num + 2, item, free + inbound, 0, 3)
            .await?;
        let old = f
            .lock(
                locks,
                num * 10,
                item,
                Supply::Purchase(line, None),
                Demand::Sales(sale, None),
                reserved,
            )
            .await?;
        let receipt = receive_po_line(
            &pool,
            ReceivePoLine {
                line_id: line,
                release_id: None,
                quantity: received.into(),
                uom_id: unit,
                location_id: f.site.bin,
                inspection: false,
                receipt_at: at(0),
            },
        )
        .await?;
        assert_eq!(receipt.rolled.len(), 1);
        let moved = &receipt.rolled[0];
        assert_eq!(moved.inbound_id, old);
        assert_eq!(moved.uom_id, f.uom);
        assert_eq!(moved.quantity, Decimal::from(reserved));
        let status: String = sqlx::query_scalar(
            "SELECT s.code FROM allocation_line l JOIN allocation_line_status s ON s.id = l.status_id
             WHERE l.id = $1",
        ).bind(old).fetch_one(&pool).await?;
        assert_eq!(status, "rolled_over");

        let Published {
            snapshot, result, ..
        } = published(&pool).await?;
        let stock = snapshot
            .opening_stock
            .iter()
            .find(|s| s.node.item_id == key(item))
            .context("received stock")?;
        assert_eq!(stock.free_qty, Decimal::from(free));
        let inventory_id = ExtKey(receipt.inventory_id);
        assert_eq!(stock.hard_inventory.len(), 1);
        assert_eq!(stock.hard_inventory[&inventory_id], Decimal::from(reserved));
        assert!(
            snapshot
                .hard_allocations
                .iter()
                .all(|a| matches!(a.supply, SupplyRef::HardInventory { .. }))
        );
        let remaining: Vec<_> = snapshot
            .supplies
            .iter()
            .filter(|s| s.node.item_id == key(item))
            .map(|s| (s.id.clone(), s.remaining_qty))
            .collect();
        check_sale(
            &result,
            sale,
            &[(
                SupplyRef::HardInventory { inventory_id },
                reserved,
                Some(moved.on_hand_id),
            )],
        )?;
        let mut expected = vec![(
            SupplyRef::AggregatedInventory(stock.node.clone()),
            free,
            None,
        )];
        if inbound > 0 {
            assert_eq!(remaining, [(key(line), Decimal::from(inbound))]);
            expected.push((external(SupplyKind::PurchaseOrderLine, line), inbound, None));
        } else {
            assert!(remaining.is_empty());
        }
        check_sale(&result, other, &expected)?;
        assert!(result.planned_orders.is_empty());
    }
    Ok(())
}

// A second copy of the catalog gives every row a fresh identity while preserving
// the same business numbers, including the unique reference and order numbers.
async fn second_catalog(pool: &PgPool) -> Result<PgPool> {
    sqlx::query("CREATE SCHEMA replay").execute(pool).await?;
    let options = pool
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", "replay")]);
    let replay = PgPool::connect_with(options).await?;
    wamn_mrp::migrate(&replay).await?;
    Ok(replay)
}

async fn business_view(pool: &PgPool, result: &PlanningResult) -> Result<NormalizedResult> {
    // Each fixture has one source per item and site and at most one job per
    // assembly. Match generated work orders by assembly and input lineage.
    let keys: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, number FROM item
         UNION ALL SELECT id, number FROM location
         UNION ALL SELECT id, number FROM demand_pool
         UNION ALL SELECT id, number FROM vendor
         UNION ALL SELECT id, number FROM bom
         UNION ALL SELECT id, number FROM bom_revision
         UNION ALL SELECT id, number FROM bom_operation_line
         UNION ALL SELECT w.id, 'work/' || i.number FROM work_order w JOIN item i ON i.id = w.item_id
         UNION ALL SELECT l.id, 'input/' || b.number FROM work_order_operation_line l
             JOIN bom_operation_line b ON b.id = l.bom_operation_line_id
         UNION ALL SELECT id, number FROM allocation_line
         UNION ALL SELECT id, number FROM purchase_order_line
         UNION ALL SELECT id, number FROM purchase_order_line_release
         UNION ALL SELECT l.id, c.number || '/' || l.number FROM sales_order_line l
             JOIN sales_order o ON o.id = l.sales_order_id JOIN customer c ON c.id = o.customer_id
         UNION ALL SELECT s.id, i.number || '/' || l.number || '/' || s.source_type
             FROM item_source s JOIN item i ON i.id = s.item_id JOIN location l ON l.id = s.site_location_id",
    ).fetch_all(pool).await?;
    // External keys also occur inside action reasons. Substitute the fixture's
    // ASCII business numbers there too, then normalize the run-local references.
    let mut rows = serde_json::to_string(result)?;
    for (id, number) in keys {
        rows = rows.replace(&id.to_string(), &number);
    }
    Ok(normalize(&serde_json::from_str(&rows)?))
}

async fn scrap_plans(pool: &PgPool, converted: bool) -> Result<[NormalizedResult; 3]> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let stock = f.stock("motors", motor, 50).await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    let rate = Decimal::new(1, 1);
    let component = f.component(bom, 1, motor, 10, rate).await?;
    f.make(pump, bom, 3).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 10, 0, 5)
        .await?;

    let (job, input) = if converted {
        let first = published(pool).await?;
        let lot = proposal(pool, first.id, pump).await?;
        let commitment = accept_proposal(pool, lot).await?;
        let job = convert_commitment(pool, commitment.id, &ConvertOptions::default()).await?;
        let (input, gross, scrap): (Uuid, Decimal, Decimal) = sqlx::query_as(
            "SELECT id, expected_quantity, scrap_allowance_rate FROM work_order_operation_line
             WHERE bom_operation_line_id = $1",
        )
        .bind(component)
        .fetch_one(pool)
        .await?;
        assert_eq!((gross, scrap), (110.into(), Decimal::ZERO));
        (job.order_id, input)
    } else {
        let job = f.work_order("pump-job", pump, 10, 0, 2, 5).await?;
        sqlx::query("UPDATE work_order SET bom_id = $2, bom_revision_id = $3 WHERE id = $1")
            .bind(job.id)
            .bind(bom.id)
            .bind(bom.revision)
            .execute(pool)
            .await?;
        let input = f.work_order_input(job, 1, motor, 100, 0, rate).await?;
        sqlx::query(
            "UPDATE work_order_operation_line SET bom_operation_line_id = $2 WHERE id = $1",
        )
        .bind(input)
        .bind(component)
        .execute(pool)
        .await?;
        (job.id, input)
    };

    let lineage: (Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT bom_id, bom_revision_id FROM work_order WHERE id = $1")
            .bind(job)
            .fetch_one(pool)
            .await?;
    assert_eq!(lineage, (Some(bom.id), Some(bom.revision)));

    let plan = async |expected: i32| -> Result<NormalizedResult> {
        let result = published(pool).await?.result;
        let need = result
            .requirement(&DemandRef::WorkOrderOperationLine(key(input)))
            .context("missing motor requirement")?;
        assert_eq!(need.required_qty, Decimal::from(expected));
        business_view(pool, &result).await
    };
    let before = plan(110).await?;
    post_build(
        pool,
        PostBuild {
            work_order_id: job,
            completed_quantity: 5.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: at(0),
            consumptions: vec![Consumption {
                input_line_id: input,
                inventory_id: stock,
                quantity: 50.into(),
                uom_id: f.uom,
            }],
        },
    )
    .await?;
    let after = plan(60).await?;
    let repeated = plan(60).await?;
    assert_eq!(after, repeated);
    Ok([before, after, repeated])
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_09_external_and_converted_inputs_agree_through_partial_build(
    pool: PgPool,
) -> Result<()> {
    let replay = second_catalog(&pool).await?;
    let converted = scrap_plans(&pool, true).await?;
    let external = scrap_plans(&replay, false).await?;
    assert_eq!(external, converted);
    Ok(())
}

async fn release_plan(pool: &PgPool, explicit_first: bool) -> Result<NormalizedResult> {
    let f = Fixture::new(pool.clone()).await?;
    let part = f.item("part").await?;
    f.buy(part, 1).await?;
    let line = f
        .purchase_line(f.purchase_order("po").await?, 1, part, 10, 0, 6)
        .await?;
    let late = f.purchase_release(line, 2, 5, 4).await?;
    let early = f.purchase_release(line, 1, 5, 2).await?;
    let so = f.sales_order("sale").await?;
    let generic = f.sales_line(so, 1, part, 5, 0, 5).await?;
    let named = f.sales_line(so, 2, part, 3, 0, 3).await?;
    let locks = f.allocation("locks").await?;
    let parent = || {
        f.lock(
            locks,
            1,
            part,
            Supply::Purchase(line, None),
            Demand::Sales(generic, None),
            5,
        )
    };
    let explicit = || {
        f.lock(
            locks,
            2,
            part,
            Supply::Purchase(line, Some(early)),
            Demand::Sales(named, None),
            3,
        )
    };
    let (a, b) = if explicit_first {
        let b = explicit().await?;
        (parent().await?, b)
    } else {
        (parent().await?, explicit().await?)
    };

    let result = published(pool).await?.result;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings.len(), 3);
    let release = |id| external(SupplyKind::PurchaseOrderLineRelease, id);
    check_sale(&result, named, &[(release(early), 3, Some(b))])?;
    check_sale(
        &result,
        generic,
        &[(release(early), 2, Some(a)), (release(late), 3, Some(a))],
    )?;
    business_view(pool, &result).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_explicit_release_wins_then_parent_uses_residual_fifo(pool: PgPool) -> Result<()> {
    let replay = second_catalog(&pool).await?;
    let forward = release_plan(&pool, false).await?;
    let reversed = release_plan(&replay, true).await?;
    assert_eq!(forward, reversed);
    Ok(())
}

async fn tied_orders(pool: &PgPool, reverse: bool) -> Result<NormalizedResult> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let kit = f.item("kit").await?;
    let seal = f.item("seal").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let assembly = f.bom("assembly", pump).await?;
    f.component(assembly, 1, kit, 1, 0).await?;
    let source = f.make(pump, assembly, 4).await?;
    sqlx::query("UPDATE item_source SET max_order_qty = 5 WHERE id = $1")
        .bind(source)
        .execute(pool)
        .await?;
    let seals = f.bom("seals", kit).await?;
    f.component(seals, 1, seal, 2, 0).await?;
    f.make(kit, seals, 1).await?;
    f.buy(seal, 1).await?;

    // Equal dates and priorities make the assignment of the three early
    // pumps observable. The remaining ten must be made in lots of at most five.
    let mut other = f.clone();
    other.customer = f.customer("second").await?;
    let mut sales = [(&f, "small", 2), (&other, "large", 11)];
    let mut purchases = [("po-a", 1), ("po-b", 2)];
    if reverse {
        sales.reverse();
        purchases.reverse();
    }
    for (customer, label, qty) in sales {
        let order = customer.sales_order(label).await?;
        customer.sales_line(order, 1, pump, qty, 0, 2).await?;
    }
    for (label, qty) in purchases {
        let order = f.purchase_order(label).await?;
        f.purchase_line(order, 1, pump, qty, 0, 1).await?;
    }

    let result = published(pool).await?.result;
    assert!(
        result
            .proposals_for_item(&key(pump))
            .any(|p| p.split_index == 2)
    );
    assert!(result.requirements.iter().any(|parent| {
        parent.node.item_id == key(kit)
            && result.requirements.iter().any(|leaf| {
                leaf.parent_requirement_id == Some(parent.id) && leaf.node.item_id == key(seal)
            })
    }));
    assert!(!result.actions.is_empty());
    business_view(pool, &result).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_16_shuffled_inserts_and_fresh_uuids_preserve_business_results(
    pool: PgPool,
) -> Result<()> {
    let replay = second_catalog(&pool).await?;
    let forward = tied_orders(&pool, false).await?;
    let reversed = tied_orders(&replay, true).await?;
    assert_eq!(forward, reversed);
    Ok(())
}

async fn simultaneous_accepts(pool: &PgPool, proposal: Uuid) -> Result<Uuid> {
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *lock)
        .await?;
    let accept = || {
        let pool = pool.clone();
        tokio::spawn(async move { accept_proposal(&pool, proposal).await })
    };
    let first = accept();
    let second = accept();
    // Hold the gate until both callers are in Postgres waiting to claim this lot.
    let limit = Duration::from_secs(10);
    timeout(limit, async {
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
    let a = timeout(limit, first).await???;
    let b = timeout(limit, second).await???;
    assert_eq!(a.id, b.id);
    assert_ne!(a.created, b.created);
    Ok(a.id)
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_17_concurrent_claim_and_admissions_preserve_authority(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 5)
        .await?;
    let first = published(&pool).await?;
    let lot = proposal(&pool, first.id, item).await?;

    let mut calls = JoinSet::new();
    for _ in 0..4 {
        let pool = pool.clone();
        calls.spawn(async move { admit(&pool, &options()).await });
    }
    // Keep the winning session alive until every contender has answered.
    let mut winner = None;
    while let Some(call) = timeout(Duration::from_secs(10), calls.join_next()).await? {
        match call? {
            Ok(handle) => assert!(winner.replace(handle).is_none(), "overlapping admissions"),
            Err(e) => assert!(e.is_run_in_progress(), "{e}"),
        }
    }
    let mut candidate = winner.context("expected one admission")?;
    assert_eq!(candidate.admission_seq(), 2);
    let extracted = extract_for_run(&pool, &candidate).await?;
    let commitment = simultaneous_accepts(&pool, lot).await?;
    persist(&pool, &candidate, &mrp_core::plan(&extracted.snapshot)?).await?;
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    let state: (Uuid, i64, i64, i64) = sqlx::query_as(
        "SELECT authoritative_run_id, published_admission_seq, last_acceptance_seq,
                (SELECT count(*) FROM mrp_commitment) FROM mrp_planning_control",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, (first.id, 1, 1, 1));

    let next = published(&pool).await?;
    let ledger: Vec<(Uuid, i64, String)> =
        sqlx::query_as("SELECT id, admission_seq, status FROM mrp_run ORDER BY admission_seq")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        ledger,
        [
            (first.id, 1, "superseded".into()),
            (candidate.run_id(), 2, "stale".into()),
            (next.id, 3, "published".into()),
        ]
    );
    assert_eq!(next.snapshot.supplies.len(), 1);
    let supply = &next.snapshot.supplies[0];
    assert_eq!(supply.kind, SupplyKind::Commitment);
    assert_eq!(supply.id, key(commitment));
    assert_eq!(supply.remaining_qty, Decimal::TEN);
    assert!(next.result.planned_orders.is_empty());
    check_sale(
        &next.result,
        sale,
        &[(external(SupplyKind::Commitment, commitment), 10, None)],
    )?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_17_newer_admission_wins_even_with_matching_acceptance_counters(
    pool: PgPool,
) -> Result<()> {
    let mut candidate = admit(&pool, &options()).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    persist(&pool, &candidate, &mrp_core::plan(&data.snapshot)?).await?;
    let earlier_id = candidate.run_id();
    assert_eq!(candidate.admission_seq(), 1);
    let later = common::seed_later_publication(&pool, earlier_id).await?;
    let authority = || {
        sqlx::query_as::<_, (Uuid, i64, i64, i64, String)>(
            "SELECT c.authoritative_run_id, c.published_admission_seq, c.last_acceptance_seq,
                earlier.base_acceptance_seq, later.status
         FROM mrp_planning_control c JOIN mrp_run later ON later.id = c.authoritative_run_id
         JOIN mrp_run earlier ON earlier.id = $1",
        )
        .bind(earlier_id)
        .fetch_one(&pool)
    };
    let before = authority().await?;
    assert_eq!(before, (later, 2, 0, 0, "published".into()));
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    assert_eq!(authority().await?, before);
    let status: String = sqlx::query_scalar("SELECT status FROM mrp_run WHERE id = $1")
        .bind(earlier_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(status, "stale");
    Ok(())
}
