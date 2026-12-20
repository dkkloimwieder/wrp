mod common;

use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{DemandRef, ExtKey, SupplyRef, SupplyType, plan};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::ops::{ReceivePoLine, receive_po_line};
use wamn_mrp::{ExtractOptions, extract};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct Schedule {
    f: Fixture,
    item: Uuid,
    line: Uuid,
    early: Uuid,
    late: Uuid,
}

impl Schedule {
    async fn new(pool: &PgPool) -> sqlx::Result<Self> {
        let f = Fixture::new(pool.clone()).await?;
        let item = f.item("part").await?;
        f.buy(item, 5).await?;
        let po = f.purchase_order("po").await?;
        let line = f.purchase_line(po, 1, item, 10, 0, 25).await?;
        let early = f.purchase_release(line, 1, 5, 2).await?;
        let late = f.purchase_release(line, 2, 5, 20).await?;
        Ok(Self {
            f,
            item,
            line,
            early,
            late,
        })
    }

    fn receipt(&self, release_id: Option<Uuid>, quantity: i32) -> ReceivePoLine {
        ReceivePoLine {
            line_id: self.line,
            release_id,
            quantity: quantity.into(),
            uom_id: self.f.uom,
            // Keep received units out of free stock so only inbound supply can cover demand.
            location_id: self.f.site.inspection,
            inspection: true,
            receipt_at: snapshot_at(),
        }
    }
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

async fn check_schedule(pool: &PgPool, expected: &[(Uuid, i32, i32)]) -> TestResult {
    let data = extract(pool, &ExtractOptions::new(snapshot_at())).await?;
    assert!(data.warnings.is_empty(), "{:?}", data.warnings);
    let supplies = data.snapshot.supplies;
    assert_eq!(supplies.len(), expected.len());
    for (row, &(id, due, qty)) in supplies.iter().zip(expected) {
        assert_eq!(row.supply_type, SupplyType::PurchaseOrderLineRelease);
        assert_eq!(row.fixed_receipt_date, Some(day(due)));
        assert_eq!(row.id, key(id));
        assert_eq!(row.remaining_qty, qty.into());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn full_receipt_of_later_release_leaves_earlier_release_open(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 5)).await?;
    check_schedule(&pool, &[(s.early, 2, 5)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn earlier_release_covers_day_two_demand_on_time(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    let so = s.f.sales_order("so").await?;
    let sale = s.f.sales_line(so, 1, s.item, 5, 0, 2).await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 5)).await?;
    let data = extract(&pool, &ExtractOptions::new(snapshot_at())).await?;
    let result = plan(&data.snapshot)?;
    let row = result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .ok_or("missing sale")?;
    assert_eq!(row.covered_on_time_qty, 5.into());
    assert_eq!(row.projected_coverage_date, Some(day(2)));
    assert!(result.planned_orders.is_empty());
    let peg = result.pegs(row.id).next().ok_or("missing peg")?;
    assert_eq!(
        peg.supply,
        SupplyRef::External {
            supply_type: SupplyType::PurchaseOrderLineRelease,
            id: key(s.early),
        }
    );
    assert_eq!(peg.pegged_qty, 5.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn partial_receipt_reduces_only_the_named_release(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 2)).await?;
    check_schedule(&pool, &[(s.early, 2, 5), (s.late, 20, 3)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_unnamed_receipts_use_fifo(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    receive_po_line(&pool, s.receipt(None, 1)).await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 2)).await?;
    check_schedule(&pool, &[(s.early, 2, 4), (s.late, 20, 3)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn closed_release_absorbs_only_its_unreceived_balance(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    sqlx::query("UPDATE purchase_order_line SET ordered_quantity = 15 WHERE id = $1")
        .bind(s.line)
        .execute(&pool)
        .await?;
    let closed = s.f.purchase_release(s.line, 3, 5, 21).await?;
    receive_po_line(&pool, s.receipt(Some(closed), 3)).await?;
    sqlx::query(
        "UPDATE purchase_order_line_release SET status_id =
        (SELECT id FROM purchase_order_line_release_status WHERE code = 'closed') WHERE id = $1",
    )
    .bind(closed)
    .execute(&pool)
    .await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 2)).await?;
    // Two of the three unnamed units finish the closed release. One reaches D2.
    receive_po_line(&pool, s.receipt(None, 3)).await?;
    check_schedule(&pool, &[(s.early, 2, 4), (s.late, 20, 3)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn posted_receipts_sum_in_base_units_and_warn_above_line_total(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 1)).await?;
    let mut cases = s.receipt(Some(s.late), 1);
    cases.uom_id = s.f.case;
    cases.quantity = Decimal::new(25, 2); // A quarter case is three units.
    receive_po_line(&pool, cases).await?;
    sqlx::query("UPDATE purchase_order_line SET received_quantity = 2 WHERE id = $1")
        .bind(s.line)
        .execute(&pool)
        .await?;
    let data = extract(&pool, &ExtractOptions::new(snapshot_at())).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains(&s.line.to_string()));
    let rows = data.snapshot.supplies;
    assert_eq!(rows.len(), 3);
    for (row, (id, qty)) in rows.iter().zip([(s.early, 5), (s.late, 1), (s.line, 2)]) {
        assert_eq!(row.id, key(id));
        assert_eq!(row.remaining_qty, qty.into());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn both_receipt_and_line_must_be_posted_to_assign_units(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    let request = s.receipt(Some(s.late), 1);
    receive_po_line(&pool, request.clone()).await?;
    let draft = receive_po_line(&pool, request.clone()).await?;
    let cancelled = receive_po_line(&pool, request).await?;
    sqlx::query(
        "UPDATE receipt SET status_id =
            (SELECT id FROM receipt_status WHERE code = 'draft') WHERE id = $1",
    )
    .bind(draft.receipt_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE receipt_line SET status_id =
            (SELECT id FROM receipt_line_status WHERE code = 'cancelled') WHERE id = $1",
    )
    .bind(cancelled.receipt_line_id)
    .execute(&pool)
    .await?;
    // The line still records three received units, only one attributed to D20.
    check_schedule(&pool, &[(s.early, 2, 3), (s.late, 20, 4)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancelling_a_release_does_not_reassign_its_posted_units(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 5)).await?;
    sqlx::query(
        "UPDATE purchase_order_line_release SET status_id =
        (SELECT id FROM purchase_order_line_release_status WHERE code = 'cancelled') WHERE id = $1",
    )
    .bind(s.late)
    .execute(&pool)
    .await?;
    check_schedule(&pool, &[(s.early, 2, 5)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_purchase_order_header_leaves_receipt_unassigned(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    let other_po = s.f.purchase_order("other").await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 2)).await?;
    let bad = receive_po_line(&pool, s.receipt(Some(s.late), 1)).await?;
    sqlx::query("UPDATE receipt SET purchase_order_id = $2 WHERE id = $1")
        .bind(bad.receipt_id)
        .bind(other_po)
        .execute(&pool)
        .await?;

    let data = extract(&pool, &ExtractOptions::new(snapshot_at())).await?;
    let rows = data.snapshot.supplies;
    assert_eq!(rows.len(), 2);
    // The mismatched unit still counts toward the line total and goes to D2 by FIFO.
    assert_eq!(rows[0].id, key(s.early));
    assert_eq!(rows[0].remaining_qty, 4.into());
    assert_eq!(rows[1].id, key(s.late));
    assert_eq!(rows[1].remaining_qty, 3.into());
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains(&bad.receipt_line_id.to_string()));
    assert!(data.warnings[0].contains(&s.line.to_string()));
    assert!(data.warnings[0].contains("purchase order"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn incompatible_receipt_unit_warns_and_keeps_valid_named_units(pool: PgPool) -> TestResult {
    let s = Schedule::new(&pool).await?;
    let (other_unit, _) = s.f.units("other").await?;
    receive_po_line(&pool, s.receipt(Some(s.late), 2)).await?;
    let bad = receive_po_line(&pool, s.receipt(Some(s.late), 1)).await?;
    sqlx::query("UPDATE receipt_line SET uom_id = $2 WHERE id = $1")
        .bind(bad.receipt_line_id)
        .bind(other_unit)
        .execute(&pool)
        .await?;
    let data = extract(&pool, &ExtractOptions::new(snapshot_at())).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains(&s.late.to_string()));
    let rows = data.snapshot.supplies;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].remaining_qty, 4.into());
    assert_eq!(rows[1].remaining_qty, 3.into());
    Ok(())
}
