mod common;

use common::allocation::{Demand, Supply};
use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{
    ActionType, DemandRef, ExtKey, HardAllocation, SupplyRef, SupplyType, plan, validate,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::ops::{ReceivePoLine, receive_po_line};
use wamn_mrp::{ExtractOptions, extract};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn options() -> ExtractOptions {
    ExtractOptions::new(snapshot_at())
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

fn external(supply_type: SupplyType, id: Uuid) -> SupplyRef {
    SupplyRef::External {
        supply_type,
        id: key(id),
    }
}

fn inventory(id: &str) -> SupplyRef {
    SupplyRef::HardInventory {
        inventory_id: ExtKey(id.to_owned()),
    }
}

fn portion(id: Uuid, supply: SupplyRef, demand: DemandRef, quantity: i32) -> HardAllocation {
    HardAllocation {
        allocation_line_id: key(id),
        supply,
        demand,
        open_qty: quantity.into(),
    }
}

async fn setup(pool: &PgPool) -> sqlx::Result<(Fixture, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 2).await?;
    Ok((f, item))
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_named_releases_win_on_both_sides_in_either_order(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let po = f.purchase_order("po").await?;
    let p = f.purchase_line(po, 1, item, 14, 0, 6).await?;
    let p2 = f.purchase_release(p, 2, 6, 4).await?;
    let p1 = f.purchase_release(p, 1, 4, 2).await?;
    let other_po = f.purchase_line(po, 2, item, 2, 0, 2).await?;
    let so = f.sales_order("so").await?;
    let s = f.sales_line(so, 1, item, 14, 0, 7).await?;
    let s2 = f.sales_release(s, 2, 5, 5).await?;
    let s1 = f.sales_release(s, 1, 6, 3).await?;
    let other_sale = f.sales_line(so, 2, item, 3, 0, 4).await?;
    let header = f.allocation("locks").await?;
    let generic = f
        .lock(
            header,
            1,
            item,
            Supply::Purchase(p, None),
            Demand::Sales(s, None),
            11,
        )
        .await?;
    let purchase = f
        .lock(
            header,
            2,
            item,
            Supply::Purchase(p, Some(p2)),
            Demand::Sales(other_sale, None),
            3,
        )
        .await?;
    let sale = f
        .lock(
            header,
            3,
            item,
            Supply::Purchase(other_po, None),
            Demand::Sales(s, Some(s2)),
            2,
        )
        .await?;

    let first = extract(&pool, &options()).await?;
    assert!(first.warnings.is_empty());
    let locks = &first.snapshot.hard_allocations;
    let early = external(SupplyType::PurchaseOrderLineRelease, p1);
    let late = external(SupplyType::PurchaseOrderLineRelease, p2);
    let balance = external(SupplyType::PurchaseOrderLine, p);
    let a = DemandRef::SalesOrderLineRelease(key(s1));
    let b = DemandRef::SalesOrderLineRelease(key(s2));
    // The two named portions leave supply buckets 4, 3, 4 and demand
    // buckets 6, 3, 3. The generic lock crosses both sets of boundaries.
    assert_eq!(locks.len(), 7);
    assert!(locks.contains(&portion(
        purchase,
        late.clone(),
        DemandRef::SalesOrderLine(key(other_sale)),
        3
    )));
    assert!(locks.contains(&portion(
        sale,
        external(SupplyType::PurchaseOrderLine, other_po),
        b.clone(),
        2
    )));
    let split: Vec<_> = locks
        .iter()
        .filter(|r| r.allocation_line_id == key(generic))
        .cloned()
        .collect();
    assert_eq!(
        split,
        [
            portion(generic, early, a.clone(), 4),
            portion(generic, late.clone(), a, 2),
            portion(generic, late, b.clone(), 1),
            portion(generic, balance.clone(), b, 2),
            portion(generic, balance, DemandRef::SalesOrderLine(key(s)), 2),
        ]
    );
    plan(&first.snapshot)?;
    assert_eq!(first, extract(&pool, &options()).await?);

    // Reinsert the same keys in reverse physical order, then make the
    // generic line newest instead of oldest.
    sqlx::raw_sql(
        "CREATE TEMP TABLE saved ON COMMIT DROP AS SELECT * FROM allocation_line;
         ALTER TABLE saved DROP COLUMN requires_inventory;
         DELETE FROM allocation_line;
         INSERT INTO allocation_line SELECT * FROM saved ORDER BY line_number DESC;",
    )
    .execute(&pool)
    .await?;
    assert_eq!(first, extract(&pool, &options()).await?);
    sqlx::query("UPDATE allocation_line SET created_at = $1 WHERE id <> $2")
        .bind(at(-1))
        .bind(generic)
        .execute(&pool)
        .await?;
    assert_eq!(first, extract(&pool, &options()).await?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_transit_first_limits_the_late_quantity_to_fifteen(pool: PgPool) -> TestResult {
    let dest = Fixture::new(pool.clone()).await?;
    let item = dest.item("motor").await?;
    let mut src = dest.clone();
    src.site = dest.site("origin", dest.site.subsidiary, 127).await?;
    src.policy(item, Policy::default()).await?;
    src.buy(item, 20).await?;
    dest.transfer(item, src.site.id, 3).await?;
    let po = src.purchase_order("po").await?;
    src.purchase_line(po, 1, item, 40, 0, 6).await?;
    let to = dest.transfer_order("to", src.site.id, 1, 4).await?;
    let line = dest.transfer_line(to, 1, item, 75, 35, 0).await?;
    let so = dest.sales_order("so").await?;
    let sale = dest.sales_line(so, 1, item, 50, 0, 4).await?;
    let header = dest.allocation("reservation").await?;
    let id = dest
        .lock(
            header,
            1,
            item,
            Supply::Transfer(line),
            Demand::Sales(sale, None),
            50,
        )
        .await?;
    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty());
    let demand = DemandRef::SalesOrderLine(key(sale));
    assert_eq!(
        data.snapshot.hard_allocations,
        [
            portion(
                id,
                external(SupplyType::TransferInTransit, line),
                demand.clone(),
                35
            ),
            portion(
                id,
                external(SupplyType::TransferAwaitingDispatch, line),
                demand.clone(),
                15
            ),
        ]
    );
    let result = plan(&data.snapshot)?;
    let row = result.requirement(&demand).ok_or("missing sale")?;
    assert_eq!(row.covered_on_time_qty, 35.into());
    assert_eq!(row.covered_late_qty, 15.into());
    assert!(row.at_risk);
    assert_eq!(row.projected_coverage_date, Some(day(9)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_08_blocked_stock_prevents_substitute_buy(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    f.stock("free", item, 4).await?;
    let hold = f.inspection_stock("hold", item, 6).await?;
    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, 10, 0, 3).await?;
    let header = f.allocation("reservation").await?;
    let id = f
        .lock(
            header,
            1,
            item,
            Supply::Inventory(&hold),
            Demand::Sales(sale, None),
            6,
        )
        .await?;
    let s = extract(&pool, &options()).await?.snapshot;
    let demand = DemandRef::SalesOrderLine(key(sale));
    assert_eq!(
        s.hard_allocations,
        [portion(id, inventory(&hold), demand.clone(), 6)]
    );
    let result = plan(&s)?;
    let row = result.requirement(&demand).ok_or("missing sale")?;
    assert_eq!(row.covered_on_time_qty, 4.into());
    assert_eq!(row.uncovered_qty, 6.into());
    assert!(
        result
            .pegs(row.id)
            .any(|p| p.supply_uncertain && p.pegged_qty == 6.into())
    );
    assert!(
        result
            .actions
            .iter()
            .any(|a| a.action_type == ActionType::BlockedAllocation)
    );
    assert!(result.planned_orders.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_receipt_moves_the_lock_onto_stock_once(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 100, 0, 2).await?;
    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, 30, 0, 3).await?;
    let header = f.allocation("reservation").await?;
    f.lock(
        header,
        1,
        item,
        Supply::Purchase(line, None),
        Demand::Sales(sale, None),
        30,
    )
    .await?;
    let receipt = receive_po_line(
        &pool,
        ReceivePoLine {
            line_id: line,
            release_id: None,
            quantity: 40.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            inspection: false,
            receipt_at: at(2),
        },
    )
    .await?;
    let data = extract(&pool, &ExtractOptions::new(at(2))).await?;
    assert!(data.warnings.is_empty());
    let s = data.snapshot;
    assert_eq!(s.opening_stock.len(), 1);
    let stock = &s.opening_stock[0];
    assert_eq!(stock.free_qty, 10.into());
    assert_eq!(
        stock.hard_inventory[&ExtKey(receipt.inventory_id.clone())],
        30.into()
    );
    assert_eq!(s.supplies.len(), 1);
    assert_eq!(s.supplies[0].remaining_qty, 60.into());
    assert_eq!(
        s.hard_allocations,
        [portion(
            receipt.rolled[0].on_hand_id,
            inventory(&receipt.inventory_id),
            DemandRef::SalesOrderLine(key(sale)),
            30
        )]
    );
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn purchase_feeds_work_and_work_feeds_transfer_dispatch(pool: PgPool) -> TestResult {
    let (f, part) = setup(&pool).await?;
    let assembly = f.item("assembly").await?;
    f.buy(assembly, 10).await?;
    let mut dest = f.clone();
    dest.site = f.site("dest", f.site.subsidiary, 127).await?;
    dest.policy(assembly, Policy::default()).await?;
    dest.transfer(assembly, f.site.id, 1).await?;
    let po = f.purchase_order("po").await?;
    let purchase = f.purchase_line(po, 1, part, 10, 0, 2).await?;
    let work = f.work_order("wo", assembly, 5, 0, 2, 5).await?;
    let input = f.work_order_input(work, 1, part, 10, 0, 100).await?;
    let to = dest.transfer_order("to", f.site.id, 5, 6).await?;
    let dispatch = dest.transfer_line(to, 1, assembly, 5, 0, 0).await?;
    let header = f.allocation("locks").await?;
    let inbound = f
        .lock(
            header,
            1,
            part,
            Supply::Purchase(purchase, None),
            Demand::WorkInput(input),
            10,
        )
        .await?;
    let outbound = f
        .lock(
            header,
            2,
            assembly,
            Supply::Work(work.id),
            Demand::Transfer(dispatch),
            5,
        )
        .await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.hard_allocations.len(), 2);
    assert!(s.hard_allocations.contains(&portion(
        inbound,
        external(SupplyType::PurchaseOrderLine, purchase),
        DemandRef::WorkOrderOperationLine(key(input)),
        10
    )));
    assert!(s.hard_allocations.contains(&portion(
        outbound,
        external(SupplyType::WorkOrder, work.id),
        DemandRef::TransferOrderLine(key(dispatch)),
        5
    )));
    plan(&s)?;
    Ok(())
}

async fn inventory_lock(
    f: &Fixture,
    item: Uuid,
    unit: Uuid,
    quantity: Decimal,
) -> sqlx::Result<Uuid> {
    let stock = f.stock("bin", item, quantity).await?;
    let sale = f
        .sales_line(f.sales_order("so").await?, 1, item, quantity, 0, 1)
        .await?;
    let mut locks = f.clone();
    locks.uom = unit;
    locks
        .lock(
            f.allocation("lock").await?,
            1,
            item,
            Supply::Inventory(&stock),
            Demand::Sales(sale, None),
            quantity,
        )
        .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn allocation_with_incompatible_unit_names_the_line(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let unit = f.units("weight").await?.0;
    let id = inventory_lock(&f, item, unit, 1.into()).await?;
    let err = extract(&pool, &options())
        .await
        .err()
        .ok_or("incompatible unit accepted")?;
    assert!(
        err.is_wrong_uom()
            && err.to_string().contains("test-lock-1")
            && err.to_string().contains(&id.to_string()),
        "{err}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn allocation_with_overflowing_product_names_the_line(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let id = inventory_lock(&f, item, f.case, 8.into()).await?;
    // Both operands fit Decimal, but 8e28 exceeds Decimal::MAX.
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 1e28 WHERE id = $1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    let err = extract(&pool, &options())
        .await
        .err()
        .ok_or("overflow accepted")?;
    assert!(
        err.is_invalid_quantity()
            && err.to_string().contains("test-lock-1")
            && err.to_string().contains(&id.to_string()),
        "{err}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn allocation_with_fractional_rate_keeps_exact_pegs_or_fails(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let id = inventory_lock(&f, item, f.case, Decimal::new(15, 1)).await?;
    // Keep a seventh decimal place through planning. Persistence checks its own scale.
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 0.000001 WHERE id = $1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    let result = plan(&snapshot)?;
    let peg = result
        .peggings
        .iter()
        .find(|p| p.allocation_line_id == Some(key(id)))
        .ok_or("missing hard peg")?;
    assert_eq!(peg.pegged_qty, Decimal::new(15, 7));

    // The same quantity at this rate needs a 29th decimal place.
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 1e-28 WHERE id = $1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    let err = extract(&pool, &options())
        .await
        .err()
        .ok_or("inexact product accepted")?;
    assert!(
        err.is_invalid_quantity() && err.to_string().contains(&id.to_string()),
        "{err}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_active_unconsumed_cases_reserve_units(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let stock = f.stock("bin", item, 40).await?;
    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, 40, 0, 4).await?;
    let supply = Supply::Inventory(&stock);
    let demand = Demand::Sales(sale, None);
    let mut cases = f.clone();
    cases.uom = f.case;
    let live = f.allocation("live").await?;
    let id = cases.lock(live, 1, item, supply, demand, 2).await?;
    sqlx::query("UPDATE allocation_line SET consumed_quantity = 1 WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await?;
    let expired = f.allocation("expired").await?;
    f.lock(expired, 1, item, supply, demand, 1).await?;
    sqlx::query("UPDATE allocation SET expires_at = $1 WHERE id = $2")
        .bind(snapshot_at())
        .bind(expired)
        .execute(&pool)
        .await?;
    let inactive = f.allocation("inactive").await?;
    f.lock(inactive, 1, item, supply, demand, 2).await?;
    sqlx::query(
        "UPDATE allocation SET status_id = (SELECT id FROM allocation_status WHERE code = 'closed')
                 WHERE id = $1",
    )
    .bind(inactive)
    .execute(&pool)
    .await?;
    let retired = f.lock(live, 2, item, supply, demand, 3).await?;
    sqlx::query(
        "UPDATE allocation_line SET status_id =
                 (SELECT id FROM allocation_line_status WHERE code = 'rolled_over') WHERE id = $1",
    )
    .bind(retired)
    .execute(&pool)
    .await?;
    let used = f.lock(live, 3, item, supply, demand, 4).await?;
    sqlx::query("UPDATE allocation_line SET consumed_quantity = quantity WHERE id = $1")
        .bind(used)
        .execute(&pool)
        .await?;
    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty());
    let s = data.snapshot;
    assert_eq!(
        s.hard_allocations,
        [portion(
            id,
            inventory(&stock),
            DemandRef::SalesOrderLine(key(sale)),
            12
        )]
    );
    assert_eq!(s.opening_stock[0].free_qty, 28.into());
    assert_eq!(s.opening_stock[0].hard_inventory[&ExtKey(stock)], 12.into());
    validate(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn clamp_both_sides_in_creation_order_and_reuse_unmatched_stock(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let stock = f.stock("bin", item, 10).await?;
    let so = f.sales_order("so").await?;
    let small = f.sales_line(so, 1, item, 3, 0, 1).await?;
    let large = f.sales_line(so, 2, item, 12, 0, 2).await?;
    let header = f.allocation("locks").await?;
    let later = f
        .lock(
            header,
            1,
            item,
            Supply::Inventory(&stock),
            Demand::Sales(large, None),
            12,
        )
        .await?;
    let first = f
        .lock(
            header,
            2,
            item,
            Supply::Inventory(&stock),
            Demand::Sales(small, None),
            6,
        )
        .await?;
    sqlx::query("UPDATE allocation_line SET created_at = $1 WHERE id = $2")
        .bind(at(-1))
        .bind(first)
        .execute(&pool)
        .await?;

    let data = extract(&pool, &options()).await?;
    assert_eq!(data.warnings.len(), 2);
    for id in [first, later] {
        assert!(data.warnings.iter().any(|w| w.contains(&id.to_string())));
    }
    let s = &data.snapshot;
    assert_eq!(s.hard_allocations.len(), 2);
    assert!(s.hard_allocations.contains(&portion(
        first,
        inventory(&stock),
        DemandRef::SalesOrderLine(key(small)),
        3
    )));
    assert!(s.hard_allocations.contains(&portion(
        later,
        inventory(&stock),
        DemandRef::SalesOrderLine(key(large)),
        7
    )));
    assert_eq!(s.opening_stock[0].hard_inventory[&ExtKey(stock)], 10.into());
    assert!(s.opening_stock[0].free_qty.is_zero());
    validate(s)?;
    assert_eq!(data, extract(&pool, &options()).await?);

    // With creation times tied, the earlier business number should still
    // reserve the three pieces even though its UUID was generated last.
    sqlx::query("UPDATE allocation_line SET created_at = $1, number = 'A' WHERE id = $2")
        .bind(snapshot_at())
        .bind(first)
        .execute(&pool)
        .await?;
    assert_eq!(
        s.hard_allocations,
        extract(&pool, &options()).await?.snapshot.hard_allocations
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_and_cross_site_endpoints_leave_no_orphan_reservations(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let stock = f.stock("bin", item, 10).await?;
    let hold = f.inspection_stock("hold", item, 4).await?;
    let so = f.sales_order("so").await?;
    let mut closed = f.clone();
    closed.order_status = "closed";
    let inactive = closed.sales_line(so, 1, item, 3, 0, 1).await?;
    let fulfilled = f.sales_line(so, 2, item, 4, 4, 300).await?;
    let live = f.sales_line(so, 3, item, 5, 0, 2).await?;
    let mut other = f.clone();
    other.site = f.site("other", f.site.subsidiary, 127).await?;
    other.policy(item, Policy::default()).await?;
    other.buy(item, 1).await?;
    let remote = other.sales_order("remote").await?;
    let wrong_site = other.sales_line(remote, 1, item, 4, 0, 2).await?;
    let po = f.purchase_order("po").await?;
    let done = f.purchase_line(po, 1, item, 5, 5, 1).await?;
    let header = f.allocation("locks").await?;
    let mut dropped = Vec::new();
    for (line, supply, demand) in [
        (1, Supply::Inventory(&stock), inactive),
        (2, Supply::Inventory(&hold), fulfilled),
        (3, Supply::Inventory(&stock), wrong_site),
        (4, Supply::Purchase(done, None), live),
    ] {
        dropped.push(
            f.lock(header, line, item, supply, Demand::Sales(demand, None), 3)
                .await?,
        );
    }
    let data = extract(&pool, &options()).await?;
    assert_eq!(data.warnings.len(), dropped.len());
    for id in dropped {
        assert!(data.warnings.iter().any(|w| w.contains(&id.to_string())));
    }
    let s = data.snapshot;
    assert!(s.hard_allocations.is_empty());
    assert!(s.blocked_inventory.is_empty());
    assert!(s.opening_stock[0].hard_inventory.is_empty());
    assert_eq!(s.opening_stock[0].free_qty, 10.into());
    validate(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn named_lock_cannot_withhold_more_than_the_sale_needs(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 10, 0, 4).await?;
    let release = f.purchase_release(line, 1, 10, 2).await?;
    let so = f.sales_order("so").await?;
    let large = f.sales_line(so, 1, item, 7, 0, 4).await?;
    let small = f.sales_line(so, 2, item, 3, 0, 4).await?;
    let header = f.allocation("locks").await?;
    let parent = f
        .lock(
            header,
            1,
            item,
            Supply::Purchase(line, None),
            Demand::Sales(large, None),
            7,
        )
        .await?;
    let named = f
        .lock(
            header,
            2,
            item,
            Supply::Purchase(line, Some(release)),
            Demand::Sales(small, None),
            8,
        )
        .await?;
    let data = extract(&pool, &options()).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains(&named.to_string()));
    let source = external(SupplyType::PurchaseOrderLineRelease, release);
    let locks = &data.snapshot.hard_allocations;
    assert_eq!(locks.len(), 2);
    assert!(locks.contains(&portion(
        named,
        source.clone(),
        DemandRef::SalesOrderLine(key(small)),
        3
    )));
    assert!(locks.contains(&portion(
        parent,
        source,
        DemandRef::SalesOrderLine(key(large)),
        7
    )));
    validate(&data.snapshot)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unpaired_named_locks_leave_both_release_balances_for_parent_locks(
    pool: PgPool,
) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let po = f.purchase_order("po").await?;
    let p = f.purchase_line(po, 1, item, 10, 0, 2).await?;
    let p1 = f.purchase_release(p, 1, 5, 1).await?;
    let p2 = f.purchase_release(p, 2, 5, 2).await?;
    let pa = f.purchase_line(po, 2, item, 5, 0, 2).await?;
    let pb = f.purchase_line(po, 3, item, 5, 0, 2).await?;
    let so = f.sales_order("so").await?;
    let s = f.sales_line(so, 1, item, 10, 0, 4).await?;
    let s1 = f.sales_release(s, 1, 5, 3).await?;
    let s2 = f.sales_release(s, 2, 5, 4).await?;
    let sa = f.sales_line(so, 2, item, 5, 0, 4).await?;
    let sb = f.sales_line(so, 3, item, 5, 0, 4).await?;
    let header = f.allocation("locks").await?;

    // Each pair of named locks competes for the same five units on side A.
    // The parent lock for side B can still use the second release in full.
    let mut ids = Vec::new();
    for (number, supply, demand) in [
        (1, Supply::Purchase(p, Some(p1)), Demand::Sales(sa, None)),
        (2, Supply::Purchase(p, Some(p2)), Demand::Sales(sa, None)),
        (3, Supply::Purchase(p, None), Demand::Sales(sb, None)),
        (4, Supply::Purchase(pa, None), Demand::Sales(s, Some(s1))),
        (5, Supply::Purchase(pa, None), Demand::Sales(s, Some(s2))),
        (6, Supply::Purchase(pb, None), Demand::Sales(s, None)),
    ] {
        ids.push(f.lock(header, number, item, supply, demand, 5).await?);
    }
    sqlx::query("UPDATE allocation_line SET created_at = $1 WHERE line_number IN (1, 4)")
        .bind(at(-1))
        .execute(&pool)
        .await?;
    let data = extract(&pool, &options()).await?;
    assert_eq!(data.warnings.len(), 2);
    for id in [ids[1], ids[4]] {
        assert!(
            data.warnings
                .iter()
                .any(|w| w.contains(&id.to_string()) && w.contains("clamped"))
        );
    }
    let locks = &data.snapshot.hard_allocations;
    assert_eq!(locks.len(), 4);
    for (id, release, sale) in [(ids[0], p1, sa), (ids[2], p2, sb)] {
        assert!(locks.contains(&portion(
            id,
            external(SupplyType::PurchaseOrderLineRelease, release),
            DemandRef::SalesOrderLine(key(sale)),
            5
        )));
    }
    for (id, purchase, release) in [(ids[3], pa, s1), (ids[5], pb, s2)] {
        assert!(locks.contains(&portion(
            id,
            external(SupplyType::PurchaseOrderLine, purchase),
            DemandRef::SalesOrderLineRelease(key(release)),
            5
        )));
    }
    validate(&data.snapshot)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_fifo_uses_time_then_release_number_in_either_insert_order(
    pool: PgPool,
) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 10, 0, 3).await?;
    let r2 = f.purchase_release(line, 2, 5, 2).await?;
    let r1 = f.purchase_release(line, 1, 5, 2).await?;
    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, 5, 0, 3).await?;
    let header = f.allocation("locks").await?;
    let lock = f
        .lock(
            header,
            1,
            item,
            Supply::Purchase(line, None),
            Demand::Sales(sale, None),
            5,
        )
        .await?;

    for (hour, expected) in [(15, r2), (9, r1)] {
        sqlx::query(
            "UPDATE purchase_order_line_release SET scheduled_at =
                     CASE release_number WHEN 1 THEN $1::timestamptz ELSE $2::timestamptz END",
        )
        .bind(at(2) + chrono::TimeDelta::hours(hour))
        .bind(at(2) + chrono::TimeDelta::hours(9))
        .execute(&pool)
        .await?;
        for direction in [1, -1] {
            sqlx::query(
                "WITH saved AS (DELETE FROM purchase_order_line_release RETURNING *)
                 INSERT INTO purchase_order_line_release
                 SELECT * FROM saved ORDER BY release_number * $1",
            )
            .bind(direction)
            .execute(&pool)
            .await?;
            let data = extract(&pool, &options()).await?;
            assert!(data.warnings.is_empty());
            assert_eq!(
                data.snapshot.hard_allocations,
                [portion(
                    lock,
                    external(SupplyType::PurchaseOrderLineRelease, expected),
                    DemandRef::SalesOrderLine(key(sale)),
                    5
                )]
            );
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn future_sale_reserves_stock_without_covering_a_current_sale(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let stock = f.stock("bin", item, 10).await?;
    let so = f.sales_order("so").await?;
    let future = f.sales_line(so, 1, item, 10, 0, 300).await?;
    let current = f.sales_line(so, 2, item, 10, 0, 2).await?;
    let header = f.allocation("locks").await?;
    f.lock(
        header,
        1,
        item,
        Supply::Inventory(&stock),
        Demand::Sales(future, None),
        10,
    )
    .await?;

    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty());
    let s = data.snapshot;
    assert_eq!(s.demands.len(), 1);
    assert_eq!(s.demands[0].demand, DemandRef::SalesOrderLine(key(current)));
    assert!(s.hard_allocations.is_empty());
    assert!(s.opening_stock[0].free_qty.is_zero());
    assert_eq!(s.opening_stock[0].hard_inventory[&ExtKey(stock)], 10.into());
    assert!(
        mrp_core::shared::pools(&s)?
            .iter()
            .all(|p| p.supplies.is_empty())
    );
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, 10.into());
    assert_eq!(result.planned_orders[0].available_date, day(2));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn future_sale_withholds_inbound_and_blocked_quantities(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let po = f.purchase_order("po").await?;
    let purchase = f.purchase_line(po, 1, item, 10, 0, 3).await?;
    let hold = f.inspection_stock("hold", item, 8).await?;
    let so = f.sales_order("so").await?;
    let future = f.sales_line(so, 1, item, 10, 0, 300).await?;
    let header = f.allocation("locks").await?;
    let demand = Demand::Sales(future, None);
    f.lock(header, 1, item, Supply::Purchase(purchase, None), demand, 6)
        .await?;
    f.lock(header, 2, item, Supply::Inventory(&hold), demand, 4)
        .await?;

    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty());
    let s = data.snapshot;
    assert!(s.demands.is_empty());
    assert!(s.hard_allocations.is_empty());
    assert_eq!(s.supplies.len(), 1);
    assert_eq!(s.supplies[0].remaining_qty, 4.into());
    assert_eq!(s.supplies[0].withheld_qty, 6.into());
    assert_eq!(s.blocked_inventory.len(), 1);
    assert_eq!(s.blocked_inventory[0].inventory_id, ExtKey(hold));
    assert_eq!(s.blocked_inventory[0].quantity, 4.into());
    validate(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn future_inputs_dispatches_and_sales_releases_keep_their_supply(pool: PgPool) -> TestResult {
    let (f, part) = setup(&pool).await?;
    let assembly = f.item("assembly").await?;
    f.buy(assembly, 10).await?;
    let mut dest = f.clone();
    dest.site = f.site("dest", f.site.subsidiary, 127).await?;
    dest.policy(assembly, Policy::default()).await?;
    dest.transfer(assembly, f.site.id, 1).await?;

    let po = f.purchase_order("po").await?;
    let purchase = f.purchase_line(po, 1, part, 12, 0, 2).await?;
    let work = f.work_order("wo", assembly, 5, 0, 300, 302).await?;
    let input = f.work_order_input(work, 1, part, 10, 0, 100).await?;
    let to = dest.transfer_order("to", f.site.id, 303, 304).await?;
    let line = dest.transfer_line(to, 1, assembly, 8, 3, 0).await?;
    let so = dest.sales_order("so").await?;
    let sale = dest.sales_line(so, 1, assembly, 6, 0, 5).await?;
    let release = dest.sales_release(sale, 1, 6, 305).await?;
    let origin = f.allocation("origin").await?;
    f.lock(
        origin,
        1,
        part,
        Supply::Purchase(purchase, None),
        Demand::WorkInput(input),
        10,
    )
    .await?;
    f.lock(
        origin,
        2,
        assembly,
        Supply::Work(work.id),
        Demand::Transfer(line),
        5,
    )
    .await?;
    let destination = dest.allocation("destination").await?;
    dest.lock(
        destination,
        1,
        assembly,
        Supply::Transfer(line),
        Demand::Sales(sale, Some(release)),
        6,
    )
    .await?;

    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty());
    let s = data.snapshot;
    assert!(s.demands.is_empty());
    assert!(s.hard_allocations.is_empty());
    // Six reserved units use all three in transit and three awaiting dispatch.
    for (supply_type, qty) in [
        (SupplyType::PurchaseOrderLine, 2),
        (SupplyType::WorkOrder, 0),
        (SupplyType::TransferInTransit, 0),
        (SupplyType::TransferAwaitingDispatch, 2),
    ] {
        let row = s
            .supplies
            .iter()
            .find(|r| r.supply_type == supply_type)
            .ok_or("missing receipt")?;
        assert_eq!(row.remaining_qty, qty.into());
    }
    validate(&s)?;

    // Once the sale is current, the awaiting leg needs the dispatch, the
    // origin job that supplies it and that job's reserved purchase.
    sqlx::query("UPDATE sales_order_line_release SET scheduled_at = $1 WHERE id = $2")
        .bind(at(5))
        .bind(release)
        .execute(&pool)
        .await?;
    let current = extract(&pool, &options()).await?;
    assert!(current.warnings.is_empty());
    let s = current.snapshot;
    assert_eq!(s.demands.len(), 3);
    assert_eq!(s.hard_allocations.len(), 4);
    for (demand, supply, qty) in [
        (
            DemandRef::TransferOrderLine(key(line)),
            external(SupplyType::WorkOrder, work.id),
            5,
        ),
        (
            DemandRef::WorkOrderOperationLine(key(input)),
            external(SupplyType::PurchaseOrderLine, purchase),
            10,
        ),
    ] {
        assert!(s.hard_allocations.iter().any(|lock| lock.demand == demand
            && lock.supply == supply
            && lock.open_qty == Decimal::from(qty)));
    }
    validate(&s)?;

    // The three units already in transit have no origin dependency.
    sqlx::query("UPDATE allocation_line SET quantity = 3 WHERE allocation_id = $1")
        .bind(destination)
        .execute(&pool)
        .await?;
    let transit = extract(&pool, &options()).await?;
    assert!(transit.warnings.is_empty());
    let s = transit.snapshot;
    assert_eq!(s.demands.len(), 1);
    assert_eq!(
        s.demands[0].demand,
        DemandRef::SalesOrderLineRelease(key(release))
    );
    assert_eq!(s.hard_allocations.len(), 1);
    assert_eq!(
        s.hard_allocations[0].supply,
        external(SupplyType::TransferInTransit, line)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_named_receipt_rolls_matching_lock_and_preserves_fifo(pool: PgPool) -> TestResult {
    check_named_receipt_locks(pool, 5, 0).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_partial_named_receipt_preserves_remaining_locks(pool: PgPool) -> TestResult {
    check_named_receipt_locks(pool, 2, 3).await
}

async fn check_named_receipt_locks(pool: PgPool, received: i32, still_reserved: i32) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 10, 0, 25).await?;
    let early = f.purchase_release(line, 1, 5, 2).await?;
    let late = f.purchase_release(line, 2, 5, 20).await?;
    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, 10, 0, 2).await?;
    let header = f.allocation("locks").await?;
    let reserve = |number, release, qty: i32| {
        f.lock(
            header,
            number,
            item,
            Supply::Purchase(line, release),
            Demand::Sales(sale, None),
            qty,
        )
    };
    let generic = reserve(1, None, 3).await?;
    let early_lock = reserve(2, Some(early), 2).await?;
    let late_lock = reserve(3, Some(late), 5).await?;
    let receipt = receive_po_line(
        &pool,
        ReceivePoLine {
            line_id: line,
            release_id: Some(late),
            quantity: received.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            inspection: false,
            receipt_at: snapshot_at(),
        },
    )
    .await?;
    assert_eq!(receipt.rolled.len(), 1);
    let rolled = &receipt.rolled[0];
    assert_eq!(rolled.inbound_id, late_lock);
    assert_eq!(rolled.quantity, received.into());

    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty(), "{:?}", data.warnings);
    let locks = &data.snapshot.hard_allocations;
    let supply = external(SupplyType::PurchaseOrderLineRelease, early);
    let demand = DemandRef::SalesOrderLine(key(sale));
    if still_reserved > 0 {
        assert_eq!(locks.len(), 4);
        assert!(locks.contains(&portion(
            late_lock,
            external(SupplyType::PurchaseOrderLineRelease, late),
            demand.clone(),
            still_reserved,
        )));
    } else {
        assert_eq!(locks.len(), 3);
    }
    assert!(locks.contains(&portion(early_lock, supply.clone(), demand.clone(), 2)));
    assert!(locks.contains(&portion(generic, supply, demand.clone(), 3)));
    assert!(locks.contains(&portion(
        rolled.on_hand_id,
        inventory(&receipt.inventory_id),
        demand,
        received
    )));
    plan(&data.snapshot)?;
    Ok(())
}

struct ReleasePair {
    purchase: Uuid,
    p1: Uuid,
    p2: Uuid,
    sale: Uuid,
    s1: Uuid,
    s2: Uuid,
}

impl ReleasePair {
    async fn new(f: &Fixture, item: Uuid) -> sqlx::Result<Self> {
        let po = f.purchase_order("po").await?;
        let purchase = f.purchase_line(po, 1, item, 10, 0, 4).await?;
        let so = f.sales_order("so").await?;
        let sale = f.sales_line(so, 1, item, 10, 0, 5).await?;
        Ok(Self {
            purchase,
            p1: f.purchase_release(purchase, 1, 5, 1).await?,
            p2: f.purchase_release(purchase, 2, 5, 2).await?,
            sale,
            s1: f.sales_release(sale, 1, 5, 3).await?,
            s2: f.sales_release(sale, 2, 5, 4).await?,
        })
    }
}

fn release_portion(id: Uuid, purchase: Uuid, sale: Uuid, quantity: i32) -> HardAllocation {
    portion(
        id,
        external(SupplyType::PurchaseOrderLineRelease, purchase),
        DemandRef::SalesOrderLineRelease(key(sale)),
        quantity,
    )
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_crossed_release_claims_keep_all_ten_units(pool: PgPool) -> TestResult {
    check_crossed_claims(pool, 1, 2).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_mirrored_release_claims_keep_all_ten_units(pool: PgPool) -> TestResult {
    check_crossed_claims(pool, 2, 1).await
}

async fn check_crossed_claims(pool: PgPool, named_purchase: i32, named_sale: i32) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let r = ReleasePair::new(&f, item).await?;
    let header = f.allocation("locks").await?;
    let reserve = |number| {
        f.lock(
            header,
            number,
            item,
            Supply::Purchase(r.purchase, (number == named_purchase).then_some(r.p1)),
            Demand::Sales(r.sale, (number == named_sale).then_some(r.s1)),
            5,
        )
    };
    for purchase_first in [true, false] {
        let (purchase, sale) = if purchase_first {
            (reserve(named_purchase).await?, reserve(named_sale).await?)
        } else {
            let sale = reserve(named_sale).await?;
            (reserve(named_purchase).await?, sale)
        };
        for older in [purchase, sale] {
            sqlx::query(
                "UPDATE allocation_line SET created_at =
                    CASE WHEN id = $1 THEN $2::timestamptz ELSE $3 END",
            )
            .bind(older)
            .bind(at(-1))
            .bind(snapshot_at())
            .execute(&pool)
            .await?;
            let data = extract(&pool, &options()).await?;
            assert!(data.warnings.is_empty(), "{:?}", data.warnings);
            let locks = &data.snapshot.hard_allocations;
            assert_eq!(locks.len(), 2);
            assert!(locks.contains(&release_portion(purchase, r.p1, r.s2, 5)));
            assert!(locks.contains(&release_portion(sale, r.p2, r.s1, 5)));
            validate(&data.snapshot)?;
        }
        sqlx::query("DELETE FROM allocation_line WHERE allocation_id = $1")
            .bind(header)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_three_claims_share_the_remaining_release_balances(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let r = ReleasePair::new(&f, item).await?;
    let header = f.allocation("locks").await?;
    let reserve = |number, purchase, sale, qty: i32| {
        f.lock(
            header,
            number,
            item,
            Supply::Purchase(r.purchase, purchase),
            Demand::Sales(r.sale, sale),
            qty,
        )
    };
    let generic = reserve(1, None, None, 2).await?;
    let purchase = reserve(2, Some(r.p1), None, 4).await?;
    let sale = reserve(3, None, Some(r.s1), 4).await?;

    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty(), "{:?}", data.warnings);
    let locks = &data.snapshot.hard_allocations;
    assert_eq!(locks.len(), 5);
    // Each named claim leaves one unit on its release for the other's generic side.
    assert!(locks.contains(&release_portion(purchase, r.p1, r.s1, 1)));
    assert!(locks.contains(&release_portion(purchase, r.p1, r.s2, 3)));
    assert!(locks.contains(&release_portion(sale, r.p1, r.s1, 1)));
    assert!(locks.contains(&release_portion(sale, r.p2, r.s1, 3)));
    assert!(locks.contains(&release_portion(generic, r.p2, r.s2, 2)));
    validate(&data.snapshot)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_oversubscribed_release_clamps_later_claim_in_either_insert_order(
    pool: PgPool,
) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let r = ReleasePair::new(&f, item).await?;
    let header = f.allocation("locks").await?;
    let reserve = |number, sale| {
        f.lock(
            header,
            number,
            item,
            Supply::Purchase(r.purchase, Some(r.p1)),
            Demand::Sales(r.sale, Some(sale)),
            4,
        )
    };
    for first in [1, 2] {
        let (a, b) = if first == 1 {
            (reserve(1, r.s1).await?, reserve(2, r.s2).await?)
        } else {
            let b = reserve(2, r.s2).await?;
            (reserve(1, r.s1).await?, b)
        };
        // Line 2 wins by age. At equal timestamps line 1 wins by business number.
        for (created, winner, loser, qa, qb) in [(at(-1), b, a, 1, 4), (snapshot_at(), a, b, 4, 1)]
        {
            sqlx::query("UPDATE allocation_line SET created_at = $1 WHERE id = $2")
                .bind(created)
                .bind(b)
                .execute(&pool)
                .await?;
            let data = extract(&pool, &options()).await?;
            assert_eq!(data.warnings.len(), 1);
            assert!(data.warnings[0].contains(&loser.to_string()));
            assert!(!data.warnings[0].contains(&winner.to_string()));
            assert!(data.warnings[0].contains("clamped from 4 to 1"));
            let locks = &data.snapshot.hard_allocations;
            assert_eq!(locks.len(), 2);
            assert!(locks.contains(&release_portion(a, r.p1, r.s1, qa)));
            assert!(locks.contains(&release_portion(b, r.p1, r.s2, qb)));
        }
        sqlx::query("DELETE FROM allocation_line WHERE allocation_id = $1")
            .bind(header)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_short_supply_leaves_named_demand_for_a_parent_lock(pool: PgPool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let r = ReleasePair::new(&f, item).await?;
    let po = f.purchase_order("short").await?;
    let short = f.purchase_line(po, 1, item, 2, 0, 1).await?;
    let header = f.allocation("locks").await?;
    let named = f
        .lock(
            header,
            1,
            item,
            Supply::Purchase(short, None),
            Demand::Sales(r.sale, Some(r.s1)),
            5,
        )
        .await?;
    let generic = f
        .lock(
            header,
            2,
            item,
            Supply::Purchase(r.purchase, None),
            Demand::Sales(r.sale, None),
            5,
        )
        .await?;
    let data = extract(&pool, &options()).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains(&named.to_string()));
    let locks = &data.snapshot.hard_allocations;
    assert_eq!(locks.len(), 3);
    assert!(locks.contains(&portion(
        named,
        external(SupplyType::PurchaseOrderLine, short),
        DemandRef::SalesOrderLineRelease(key(r.s1)),
        2
    )));
    assert!(locks.contains(&release_portion(generic, r.p1, r.s1, 3)));
    assert!(locks.contains(&release_portion(generic, r.p1, r.s2, 2)));
    validate(&data.snapshot)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_named_sales_release_uses_transit_before_dispatch(pool: PgPool) -> TestResult {
    let dest = Fixture::new(pool.clone()).await?;
    let item = dest.item("part").await?;
    let mut src = dest.clone();
    src.site = dest.site("origin", dest.site.subsidiary, 127).await?;
    src.policy(item, Policy::default()).await?;
    src.buy(item, 2).await?;
    dest.transfer(item, src.site.id, 3).await?;
    let order = dest.transfer_order("to", src.site.id, 1, 4).await?;
    let line = dest.transfer_line(order, 1, item, 10, 4, 1).await?;
    let so = dest.sales_order("so").await?;
    let sale = dest.sales_line(so, 1, item, 9, 0, 5).await?;
    let s1 = dest.sales_release(sale, 1, 4, 4).await?;
    let s2 = dest.sales_release(sale, 2, 5, 5).await?;
    let header = dest.allocation("locks").await?;
    let generic = dest
        .lock(
            header,
            1,
            item,
            Supply::Transfer(line),
            Demand::Sales(sale, None),
            4,
        )
        .await?;
    let named = dest
        .lock(
            header,
            2,
            item,
            Supply::Transfer(line),
            Demand::Sales(sale, Some(s2)),
            5,
        )
        .await?;
    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty(), "{:?}", data.warnings);
    let locks = &data.snapshot.hard_allocations;
    let transit = external(SupplyType::TransferInTransit, line);
    let awaiting = external(SupplyType::TransferAwaitingDispatch, line);
    let late = DemandRef::SalesOrderLineRelease(key(s2));
    assert_eq!(locks.len(), 3);
    assert!(locks.contains(&portion(named, transit, late.clone(), 3)));
    assert!(locks.contains(&portion(named, awaiting.clone(), late, 2)));
    assert!(locks.contains(&portion(
        generic,
        awaiting,
        DemandRef::SalesOrderLineRelease(key(s1)),
        4
    )));
    validate(&data.snapshot)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_explicit_supply_beats_older_generic_supply_with_named_demand(
    pool: PgPool,
) -> TestResult {
    check_release_priority(pool, true).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_explicit_demand_beats_older_generic_demand_with_named_supply(
    pool: PgPool,
) -> TestResult {
    check_release_priority(pool, false).await
}

async fn check_release_priority(pool: PgPool, generic_supply: bool) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let (p1_qty, s1_qty) = if generic_supply { (5, 10) } else { (10, 5) };
    let po = f.purchase_order("po").await?;
    let purchase = f.purchase_line(po, 1, item, p1_qty + 5, 0, 4).await?;
    let p1 = f.purchase_release(purchase, 1, p1_qty, 1).await?;
    let p2 = f.purchase_release(purchase, 2, 5, 2).await?;
    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, s1_qty + 5, 0, 5).await?;
    let s1 = f.sales_release(sale, 1, s1_qty, 3).await?;
    let s2 = f.sales_release(sale, 2, 5, 4).await?;
    let header = f.allocation("locks").await?;
    let (older, newer) = if generic_supply {
        ((p2, s1), (p1, s2))
    } else {
        ((p1, s2), (p2, s1))
    };
    let reserve = |number| {
        let (supply, demand, qty) = if number == 1 {
            (
                (!generic_supply).then_some(p1),
                generic_supply.then_some(s1),
                10,
            )
        } else {
            (Some(newer.0), Some(newer.1), 5)
        };
        f.lock(
            header,
            number,
            item,
            Supply::Purchase(purchase, supply),
            Demand::Sales(sale, demand),
            qty,
        )
    };
    for order in [[1, 2], [2, 1]] {
        let first = reserve(order[0]).await?;
        let second = reserve(order[1]).await?;
        let (a, b) = if order[0] == 1 {
            (first, second)
        } else {
            (second, first)
        };
        sqlx::query("UPDATE allocation_line SET created_at = $1 WHERE id = $2")
            .bind(at(-1))
            .bind(a)
            .execute(&pool)
            .await?;

        let data = extract(&pool, &options()).await?;
        assert_eq!(data.warnings.len(), 1);
        assert!(
            data.warnings[0].contains(&a.to_string()),
            "{:?}",
            data.warnings
        );
        assert!(data.warnings[0].contains("clamped from 10 to 5"));
        let locks = &data.snapshot.hard_allocations;
        assert_eq!(locks.len(), 2);
        assert!(locks.contains(&release_portion(a, older.0, older.1, 5)));
        assert!(locks.contains(&release_portion(b, newer.0, newer.1, 5)));
        validate(&data.snapshot)?;
        sqlx::query("DELETE FROM allocation_line WHERE allocation_id = $1")
            .bind(header)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unrelated_blanket_total_cannot_overflow_allocation_extraction(pool: PgPool) -> TestResult {
    let (mut f, item) = setup(&pool).await?;
    let r = ReleasePair::new(&f, item).await?;
    let header = f.allocation("locks").await?;
    let lock = f
        .lock(
            header,
            1,
            item,
            Supply::Purchase(r.purchase, None),
            Demand::Sales(r.sale, None),
            5,
        )
        .await?;

    // Each release converts to 5e28 base units. Only their sum exceeds Decimal::MAX.
    f.uom = f.case;
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 1e18 WHERE id = $1")
        .bind(f.uom)
        .execute(&pool)
        .await?;
    let po = f.purchase_order("blanket").await?;
    let blanket = f.purchase_line(po, 1, item, 0, 0, 4).await?;
    sqlx::query("UPDATE purchase_order_line SET ordered_quantity = NULL WHERE id = $1")
        .bind(blanket)
        .execute(&pool)
        .await?;
    for number in [1, 2] {
        f.purchase_release(blanket, number, 50_000_000_000_i64, number)
            .await?;
    }
    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty(), "{:?}", data.warnings);
    assert_eq!(data.snapshot.supplies.len(), 4);
    assert_eq!(
        data.snapshot.hard_allocations,
        [release_portion(lock, r.p1, r.s1, 5)]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_unused_explicit_units_return_to_their_original_fifo_position(
    pool: PgPool,
) -> TestResult {
    let (f, item) = setup(&pool).await?;
    let r = ReleasePair::new(&f, item).await?;
    let header = f.allocation("locks").await?;
    let reserve = |number, purchase, sale, qty: i32| {
        f.lock(
            header,
            number,
            item,
            Supply::Purchase(r.purchase, purchase),
            Demand::Sales(r.sale, sale),
            qty,
        )
    };
    let older = reserve(1, None, Some(r.s1), 3).await?;
    let named = reserve(2, Some(r.p1), Some(r.s1), 5).await?;
    let generic = reserve(3, None, None, 5).await?;

    let data = extract(&pool, &options()).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains(&named.to_string()));
    let locks = &data.snapshot.hard_allocations;
    assert_eq!(locks.len(), 4);
    // The first claim skips P1. S1 can then accept only two of its five units.
    assert!(locks.contains(&release_portion(older, r.p2, r.s1, 3)));
    assert!(locks.contains(&release_portion(named, r.p1, r.s1, 2)));
    let split: Vec<_> = locks
        .iter()
        .filter(|lock| lock.allocation_line_id == key(generic))
        .cloned()
        .collect();
    assert_eq!(
        split,
        [
            release_portion(generic, r.p1, r.s2, 3),
            release_portion(generic, r.p2, r.s2, 2),
        ]
    );
    validate(&data.snapshot)?;
    Ok(())
}
