mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use common::allocation::{Demand, Supply};
use common::{Fixture, at};
use rust_decimal::Decimal;
use sqlx::PgPool;
use tokio::sync::Barrier;
use uuid::Uuid;
use wamn_mrp::Error;
use wamn_mrp::ops::{Consumption, PostBuild, ReceivePoLine, post_build, receive_po_line};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct Purchase {
    f: Fixture,
    item: Uuid,
    line: Uuid,
    sales: Uuid,
    allocation: Uuid,
}

async fn purchase(pool: &PgPool) -> sqlx::Result<Purchase> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    let po = f.purchase_order("PO").await?;
    let line = f.purchase_line(po, 10, item, 100, 0, 2).await?;
    let sales = f.sales_order("SO").await?;
    let allocation = f.allocation("reserve").await?;
    Ok(Purchase {
        f,
        item,
        line,
        sales,
        allocation,
    })
}

impl Purchase {
    fn receipt(&self, qty: i32) -> ReceivePoLine {
        ReceivePoLine {
            line_id: self.line,
            release_id: None,
            quantity: qty.into(),
            uom_id: self.f.uom,
            location_id: self.f.site.bin,
            inspection: false,
            receipt_at: at(2),
        }
    }

    async fn reserve(
        &self,
        number: i32,
        qty: i32,
        need: i32,
        release: Option<Uuid>,
    ) -> sqlx::Result<Uuid> {
        let sale = self
            .f
            .sales_line(self.sales, number, self.item, qty, 0, need)
            .await?;
        self.f
            .lock(
                self.allocation,
                number,
                self.item,
                Supply::Purchase(self.line, release),
                Demand::Sales(sale, None),
                qty,
            )
            .await
    }
}

async fn lock_state(pool: &PgPool, id: Uuid) -> sqlx::Result<(String, Decimal, Decimal)> {
    sqlx::query_as(
        "SELECT s.code, l.quantity, l.consumed_quantity FROM allocation_line l
         JOIN allocation_line_status s ON s.id = l.status_id WHERE l.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

// Return physical and free balances in the family base unit.
async fn balances(pool: &PgPool, id: &str) -> sqlx::Result<(Decimal, Decimal)> {
    sqlx::query_as(
        "SELECT i.quantity * stock.conversion_rate,
                i.quantity * stock.conversion_rate - COALESCE(
                    sum((l.quantity - l.consumed_quantity) * u.conversion_rate)
                    FILTER (WHERE s.active), 0)
         FROM inventory i JOIN unit_of_measure stock ON stock.id = i.uom_id
         LEFT JOIN allocation_line l ON l.supply_inventory_id = i.id
         LEFT JOIN unit_of_measure u ON u.id = l.uom_id
         LEFT JOIN allocation_line_status s ON s.id = l.status_id
         WHERE i.id = $1 GROUP BY i.id, stock.conversion_rate",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_receipt_reserves_thirty_and_leaves_ten_free(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let inbound = p.reserve(10, 30, 5, None).await?;
    let outcome = receive_po_line(&pool, p.receipt(40)).await?;
    assert_eq!(outcome.rolled.len(), 1);
    let moved = &outcome.rolled[0];
    assert_eq!(moved.inbound_id, inbound);
    assert_eq!(moved.quantity, Decimal::from(30));
    assert_eq!(
        lock_state(&pool, inbound).await?,
        ("rolled_over".into(), 30.into(), 0.into())
    );
    assert_eq!(
        lock_state(&pool, moved.on_hand_id).await?,
        ("active".into(), 30.into(), 0.into())
    );
    assert_eq!(
        balances(&pool, &outcome.inventory_id).await?,
        (40.into(), 10.into())
    );

    let totals: (Decimal, Decimal, i64) = sqlx::query_as(
        "SELECT p.received_quantity, p.ordered_quantity - p.received_quantity,
                (SELECT count(*) FROM allocation_line l
                 JOIN allocation_line_status s ON s.id = l.status_id
                 WHERE l.supply_purchase_order_line_id = p.id AND s.active)
         FROM purchase_order_line p WHERE p.id = $1",
    )
    .bind(p.line)
    .fetch_one(&pool)
    .await?;
    assert_eq!(totals, (40.into(), 60.into(), 0));

    let posted: (String, String, Decimal, Uuid) = sqlx::query_as(
        "SELECT rs.code, ls.code, rl.received_quantity, rl.uom_id
         FROM receipt r JOIN receipt_status rs ON rs.id = r.status_id
         JOIN receipt_line rl ON rl.receipt_id = r.id
         JOIN receipt_line_status ls ON ls.id = rl.status_id
         JOIN allocation_line a ON a.origin_receipt_line_id = rl.id
         JOIN allocation_line old ON old.id = $1 AND old.allocation_id = a.allocation_id
              AND old.demand_sales_order_line_id = a.demand_sales_order_line_id
         WHERE r.id = $2 AND rl.id = $3 AND rl.purchase_order_line_id = $4
           AND a.id = $5 AND a.supply_inventory_id = $6 AND r.receipt_at = $7",
    )
    .bind(inbound)
    .bind(outcome.receipt_id)
    .bind(outcome.receipt_line_id)
    .bind(p.line)
    .bind(moved.on_hand_id)
    .bind(&outcome.inventory_id)
    .bind(at(2))
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        posted,
        ("posted".into(), "posted".into(), 40.into(), p.f.uom)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_one_case_against_eight_pieces(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    p.reserve(10, 8, 5, None).await?;
    let mut request = p.receipt(1);
    request.uom_id = p.f.case;
    let outcome = receive_po_line(&pool, request).await?;
    assert_eq!(outcome.rolled[0].uom_id, p.f.uom);
    assert_eq!(outcome.rolled[0].quantity, Decimal::from(8));
    assert_eq!(
        balances(&pool, &outcome.inventory_id).await?,
        (12.into(), 4.into())
    );
    let units: (Decimal, Uuid, Decimal, Uuid, Uuid, Decimal) = sqlx::query_as(
        "SELECT p.received_quantity, i.uom_id, r.received_quantity, r.uom_id, l.uom_id,
                (l.quantity - l.consumed_quantity) * u.conversion_rate
         FROM receipt_line r JOIN purchase_order_line p ON p.id = r.purchase_order_line_id
         JOIN allocation_line l ON l.origin_receipt_line_id = r.id
         JOIN unit_of_measure u ON u.id = l.uom_id
         JOIN inventory i ON i.id = l.supply_inventory_id
         WHERE r.id = $1 AND i.id = $2 AND l.id = $3",
    )
    .bind(outcome.receipt_line_id)
    .bind(outcome.inventory_id)
    .bind(outcome.rolled[0].on_hand_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        units,
        (12.into(), p.f.uom, 1.into(), p.f.case, p.f.uom, 8.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn case_line_accepts_only_exact_receipts_and_preserves_totals(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    sqlx::query("UPDATE purchase_order_line SET uom_id = $1 WHERE id = $2")
        .bind(p.f.case)
        .bind(p.line)
        .execute(&pool)
        .await?;
    rejected_receipt(&pool, p.receipt(1), |error| {
        let message = error.to_string();
        assert!(message.contains(&p.line.to_string()), "{message}");
        assert!(message.contains("quantity 1 "), "{message}");
        assert!(message.contains(&p.f.case.to_string()), "{message}");
        error.is_invalid_quantity()
    })
    .await?;

    for (pieces, cases) in [
        (12, 1.into()),
        (6, Decimal::new(15, 1)),
        (6, 2.into()),
        (12, 3.into()),
    ] {
        let result = receive_po_line(&pool, p.receipt(pieces)).await?;
        assert_eq!(
            balances(&pool, &result.inventory_id).await?,
            (pieces.into(), pieces.into())
        );
        let received: Decimal =
            sqlx::query_scalar("SELECT received_quantity FROM purchase_order_line WHERE id = $1")
                .bind(p.line)
                .fetch_one(&pool)
                .await?;
        assert_eq!(received, cases);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn receipt_rejects_an_inexact_product_with_an_eleven_place_rate(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 0.99999999999 WHERE id = $1")
        .bind(p.f.case)
        .execute(&pool)
        .await?;
    let quantity = Decimal::from_str_exact("999999999999.999999")?;
    sqlx::query("UPDATE purchase_order_line SET ordered_quantity = $1 WHERE id = $2")
        .bind(quantity)
        .bind(p.line)
        .execute(&pool)
        .await?;
    let lock = p.reserve(10, 2, 3, None).await?;
    let mut receipt = p.receipt(1);
    receipt.uom_id = p.f.case;
    receipt.quantity = quantity;

    // The exact movement is 999999999989.99999900000000001 base units.
    let result = receive_po_line(&pool, receipt).await;
    let stored: (Decimal, Option<Decimal>) = sqlx::query_as(
        "SELECT received_quantity, (SELECT quantity FROM inventory)
         FROM purchase_order_line WHERE id = $1",
    )
    .bind(p.line)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored,
        (Decimal::ZERO, None),
        "inexact receipt changed the PO and stock"
    );
    assert!(
        result.as_ref().is_err_and(Error::is_invalid_quantity),
        "{result:?}"
    );
    assert_eq!(lock_state(&pool, lock).await?.0, "active");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn reverse_conversion_rejects_an_inexact_purchase_line_receipt(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 0.99999999999 WHERE id = $1")
        .bind(p.f.case)
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE purchase_order_line SET uom_id = $1, ordered_quantity = 999999999999.999999
         WHERE id = $2",
    )
    .bind(p.f.case)
    .bind(p.line)
    .execute(&pool)
    .await?;

    let mut receipt = p.receipt(1);
    receipt.quantity = Decimal::from_str_exact("999999999989.999999")?;
    rejected_receipt(&pool, receipt, |error| {
        error.is_invalid_quantity()
            && error
                .to_string()
                .contains(&format!("purchase line {}", p.line))
    })
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn receipt_cannot_round_up_to_a_whole_reserved_unit(pool: PgPool) -> TestResult {
    let mut p = purchase(&pool).await?;
    p.f.uom = p.f.case;
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 1e-28 WHERE id = $1")
        .bind(p.f.uom)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE purchase_order_line SET uom_id = $1 WHERE id = $2")
        .bind(p.f.uom)
        .bind(p.line)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item SET stock_uom_id = $1 WHERE id = $2")
        .bind(p.f.uom)
        .bind(p.item)
        .execute(&pool)
        .await?;
    let lock = p.reserve(10, 2, 3, None).await?;
    let mut receipt = p.receipt(1);
    receipt.quantity = Decimal::new(6, 1);
    rejected_receipt(&pool, receipt, Error::is_invalid_quantity).await?;
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 2.into(), 0.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn receipt_rejects_inexact_stock_quantity(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    sqlx::query("UPDATE item SET stock_uom_id = $1 WHERE id = $2")
        .bind(p.f.case)
        .bind(p.item)
        .execute(&pool)
        .await?;
    rejected_receipt(&pool, p.receipt(1), Error::is_invalid_quantity).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn successive_receipts_roll_only_the_remaining_quantity(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let lock = p.reserve(10, 30, 5, None).await?;
    let first = receive_po_line(&pool, p.receipt(20)).await?;
    assert_eq!(first.rolled[0].quantity, Decimal::from(20));
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 10.into(), 0.into())
    );
    let second = receive_po_line(&pool, p.receipt(20)).await?;
    assert_ne!(first.inventory_id, second.inventory_id);
    assert_eq!(second.rolled[0].quantity, Decimal::from(10));
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("rolled_over".into(), 10.into(), 0.into())
    );
    assert_eq!(
        balances(&pool, &second.inventory_id).await?,
        (20.into(), 10.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn competing_locks_use_need_then_creation_then_id(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let late = p.reserve(10, 10, 9, None).await?;
    let tied_a = p.reserve(20, 10, 5, None).await?;
    let tied_b = p.reserve(30, 10, 5, None).await?;
    let older = p.reserve(40, 10, 5, None).await?;
    let urgent = p.reserve(50, 10, 3, None).await?;
    sqlx::query("UPDATE allocation_line SET created_at = $2 WHERE id = $1")
        .bind(older)
        .bind(at(-1))
        .execute(&pool)
        .await?;
    let result = receive_po_line(&pool, p.receipt(35)).await?;
    let moved: Vec<_> = result
        .rolled
        .iter()
        .map(|r| (r.inbound_id, r.quantity))
        .collect();
    assert_eq!(
        moved,
        vec![
            (urgent, 10.into()),
            (older, 10.into()),
            (tied_a.min(tied_b), 10.into()),
            (tied_a.max(tied_b), 5.into())
        ]
    );
    assert_eq!(
        lock_state(&pool, late).await?,
        ("active".into(), 10.into(), 0.into())
    );
    Ok(())
}

async fn two_releases(pool: &PgPool, late_qty: i32) -> sqlx::Result<(Purchase, Uuid, Uuid)> {
    let p = purchase(pool).await?;
    sqlx::query("UPDATE purchase_order_line SET ordered_quantity = $2 WHERE id = $1")
        .bind(p.line)
        .bind(1 + late_qty)
        .execute(pool)
        .await?;
    let early = p.f.purchase_release(p.line, 1, 1, 1).await?;
    let late = p.f.purchase_release(p.line, 2, late_qty, 2).await?;
    Ok((p, early, late))
}

#[sqlx::test(migrations = "../../migrations")]
async fn receipt_checks_allocation_units_on_other_releases_and_rollover(
    pool: PgPool,
) -> TestResult {
    let (p, early, late) = two_releases(&pool, 1).await?;
    let lock = p.reserve(1, 1, 2, Some(late)).await?;
    sqlx::query("UPDATE allocation_line SET uom_id = $2 WHERE id = $1")
        .bind(lock)
        .bind(p.f.units("weight").await?.0)
        .execute(&pool)
        .await?;
    for release in [early, late] {
        let mut request = p.receipt(1);
        request.release_id = Some(release);
        rejected_receipt(&pool, request, |e| {
            e.is_wrong_uom() && e.to_string().contains(&lock.to_string())
        })
        .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn named_receipt_cannot_displace_an_unnamed_receipt_onto_reserved_supply(
    pool: PgPool,
) -> TestResult {
    let (p, early, late) = two_releases(&pool, 1).await?;
    let lock = p.reserve(1, 1, 2, Some(late)).await?;
    let first = receive_po_line(&pool, p.receipt(1)).await?;
    assert!(first.rolled.is_empty());

    let state = || {
        sqlx::query_scalar::<_, String>(
            "SELECT ROW(
            ARRAY(SELECT p::text FROM purchase_order_line p ORDER BY id),
            ARRAY(SELECT r::text FROM purchase_order_line_release r ORDER BY id),
            ARRAY(SELECT i::text FROM inventory i ORDER BY id),
            ARRAY(SELECT h::text FROM receipt h ORDER BY id),
            ARRAY(SELECT l::text FROM receipt_line l ORDER BY id),
            ARRAY(SELECT a::text FROM allocation a ORDER BY id),
            ARRAY(SELECT l::text FROM allocation_line l ORDER BY id)
         )::text",
        )
        .fetch_one(&pool)
    };
    let before = state().await?;
    let mut named = p.receipt(1);
    named.release_id = Some(early);
    let result = receive_po_line(&pool, named).await;
    assert!(
        result.as_ref().is_err_and(
            |e| e.is_overallocated_release() && e.to_string().contains(&late.to_string())
        ),
        "expected a reservation conflict on D2: {result:?}"
    );
    assert_eq!(state().await?, before);

    // The same quantity can still be received against the reserved release.
    let mut retry = p.receipt(1);
    retry.release_id = Some(late);
    let receipt = receive_po_line(&pool, retry).await?;
    assert_eq!(receipt.rolled.len(), 1);
    assert_eq!(receipt.rolled[0].inbound_id, lock);
    assert_eq!(receipt.rolled[0].quantity, Decimal::ONE);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn named_then_unnamed_receipt_rolls_the_second_release_reservation(
    pool: PgPool,
) -> TestResult {
    let (p, early, late) = two_releases(&pool, 1).await?;
    let lock = p.reserve(1, 1, 2, Some(late)).await?;
    let mut named = p.receipt(1);
    named.release_id = Some(early);
    assert!(receive_po_line(&pool, named).await?.rolled.is_empty());
    let receipt = receive_po_line(&pool, p.receipt(1)).await?;
    assert_eq!(receipt.rolled.len(), 1);
    assert_eq!(receipt.rolled[0].inbound_id, lock);
    assert_eq!(receipt.rolled[0].quantity, Decimal::ONE);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn named_receipt_can_displace_only_unreserved_units(pool: PgPool) -> TestResult {
    let (p, early, late) = two_releases(&pool, 2).await?;
    let lock = p.reserve(1, 1, 2, Some(late)).await?;
    let other = p.reserve(2, 1, 3, Some(late)).await?;
    receive_po_line(&pool, p.receipt(1)).await?;
    let mut named = p.receipt(1);
    named.release_id = Some(early);
    // Neither lock alone exceeds the remaining unit, but together they do.
    assert!(
        receive_po_line(&pool, named.clone())
            .await
            .is_err_and(|e| e.is_overallocated_release())
    );
    sqlx::query(
        "UPDATE allocation_line SET status_id =
                 (SELECT id FROM allocation_line_status WHERE code = 'closed') WHERE id = $1",
    )
    .bind(other)
    .execute(&pool)
    .await?;
    assert!(receive_po_line(&pool, named).await?.rolled.is_empty());
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 1.into(), 0.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unnamed_receipt_caps_each_release_before_rolling_parent_locks(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let late = p.f.purchase_release(p.line, 1, 95, 20).await?;
    let early = p.f.purchase_release(p.line, 2, 5, 2).await?;
    let mut named = p.receipt(1);
    named.release_id = Some(late);
    receive_po_line(&pool, named).await?;
    receive_po_line(&pool, p.receipt(1)).await?;

    let parent = p.reserve(10, 3, 1, None).await?;
    let later_lock = p.reserve(20, 5, 2, Some(late)).await?;
    let earlier_lock = p.reserve(30, 1, 3, Some(early)).await?;
    // Four units finish the early release. Only two reach the later one,
    // even though its sale is due sooner. The parent gets the three free units.
    let receipt = receive_po_line(&pool, p.receipt(6)).await?;
    let moved: Vec<_> = receipt
        .rolled
        .iter()
        .map(|r| (r.inbound_id, r.quantity))
        .collect();
    assert_eq!(
        moved,
        [
            (earlier_lock, 1.into()),
            (later_lock, 2.into()),
            (parent, 3.into())
        ]
    );
    assert_eq!(
        lock_state(&pool, later_lock).await?,
        ("active".into(), 3.into(), 0.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn release_precedes_parent_and_excludes_other_releases(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let a = p.f.purchase_release(p.line, 1, 50, 2).await?;
    let b = p.f.purchase_release(p.line, 2, 50, 3).await?;
    let other = p.reserve(10, 10, 2, Some(b)).await?;
    let parent = p.reserve(20, 10, 3, None).await?;
    let specific = p.reserve(30, 10, 8, Some(a)).await?;
    let mut request = p.receipt(15);
    request.release_id = Some(a);
    let result = receive_po_line(&pool, request).await?;
    let moved: Vec<_> = result
        .rolled
        .iter()
        .map(|r| (r.inbound_id, r.quantity))
        .collect();
    assert_eq!(moved, vec![(specific, 10.into()), (parent, 5.into())]);
    let posted: (Uuid, Decimal) = sqlx::query_as(
        "SELECT purchase_order_line_release_id, received_quantity FROM receipt_line WHERE id = $1",
    )
    .bind(result.receipt_line_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(posted, (a, 15.into()));
    let generic = receive_po_line(&pool, p.receipt(20)).await?;
    assert_eq!(generic.rolled.len(), 1);
    assert_eq!(generic.rolled[0].inbound_id, parent);
    assert_eq!(generic.rolled[0].quantity, Decimal::from(5));
    assert_eq!(
        lock_state(&pool, other).await?,
        ("active".into(), 10.into(), 0.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inspection_stock_keeps_its_active_reservation(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    p.reserve(10, 10, 3, None).await?;
    let mut request = p.receipt(10);
    request.inspection = true;
    request.location_id = p.f.site.inspection;
    let result = receive_po_line(&pool, request).await?;
    let flags: (String, bool, bool) = sqlx::query_as(
        "SELECT s.code, s.active, ls.active FROM inventory i
         JOIN inventory_status s ON s.id = i.status_id
         JOIN allocation_line l ON l.supply_inventory_id = i.id
         JOIN allocation_line_status ls ON ls.id = l.status_id
         WHERE i.id = $1 AND i.location_id = $2",
    )
    .bind(result.inventory_id)
    .bind(p.f.site.inspection)
    .fetch_one(&pool)
    .await?;
    assert_eq!(flags, ("inspection".into(), false, true));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unreserved_over_receipt_is_all_free(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let outcome = receive_po_line(&pool, p.receipt(105)).await?;
    assert!(outcome.rolled.is_empty(), "unexpected reservation");
    assert_eq!(
        balances(&pool, &outcome.inventory_id).await?,
        (105.into(), 105.into())
    );
    let received: Decimal =
        sqlx::query_scalar("SELECT received_quantity FROM purchase_order_line WHERE id = $1")
            .bind(p.line)
            .fetch_one(&pool)
            .await?;
    assert_eq!(received, Decimal::from(105));
    Ok(())
}

async fn rejected_receipt(
    pool: &PgPool,
    request: ReceivePoLine,
    check: impl FnOnce(&Error) -> bool,
) -> TestResult {
    let result = receive_po_line(pool, request).await;
    assert!(
        result.as_ref().is_err_and(check),
        "unexpected receipt result {result:?}"
    );
    let counts: (i64, i64, i64, Decimal) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM receipt), (SELECT count(*) FROM receipt_line),
                (SELECT count(*) FROM inventory),
                (SELECT sum(received_quantity) FROM purchase_order_line)",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(counts, (0, 0, 0, Decimal::ZERO));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_system_setting_rolls_back_reserved_receipt(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let lock = p.reserve(10, 5, 3, None).await?;
    sqlx::query("DELETE FROM system_setting")
        .execute(&pool)
        .await?;
    rejected_receipt(&pool, p.receipt(5), Error::is_database).await?;
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 5.into(), 0.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_receipts_write_nothing(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let mut bad = p.receipt(2);
    bad.line_id = Uuid::nil();
    rejected_receipt(&pool, bad, Error::is_unknown_id).await?;
    rejected_receipt(&pool, p.receipt(0), Error::is_invalid_quantity).await?;
    let mut bad = p.receipt(2);
    bad.uom_id = p.f.units("weight").await?.0;
    rejected_receipt(&pool, bad, Error::is_wrong_uom).await?;
    let mut bad = p.receipt(2);
    bad.location_id = p.f.site("remote", p.f.site.subsidiary, 127).await?.bin;
    rejected_receipt(&pool, bad, Error::is_invalid_location).await?;
    sqlx::query(
        "UPDATE location SET type_id = (SELECT id FROM location_type WHERE code = 'zone')
         WHERE id = $1",
    )
    .bind(p.f.site.bin)
    .execute(&pool)
    .await?;
    rejected_receipt(&pool, p.receipt(2), Error::is_invalid_location).await?;
    sqlx::query(
        "UPDATE purchase_order_line SET status_id =
         (SELECT id FROM purchase_order_line_status WHERE code = 'closed') WHERE id = $1",
    )
    .bind(p.line)
    .execute(&pool)
    .await?;
    let mut closed = p.receipt(2);
    closed.location_id = p.f.site.id;
    rejected_receipt(&pool, closed, Error::is_closed).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn simultaneous_receipts_cannot_roll_the_same_portion_twice(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let lock = p.reserve(10, 30, 5, None).await?;
    let barrier = Arc::new(Barrier::new(2));
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..2 {
        let request = p.receipt(25);
        let pool = pool.clone();
        let barrier = barrier.clone();
        calls.spawn(async move {
            barrier.wait().await;
            receive_po_line(&pool, request).await
        });
    }
    let mut rolls = Vec::new();
    while let Some(call) = tokio::time::timeout(Duration::from_secs(10), calls.join_next()).await? {
        let posted = call??;
        assert_eq!(posted.rolled.len(), 1);
        assert_eq!(posted.rolled[0].inbound_id, lock);
        rolls.push(posted.rolled[0].quantity);
    }
    rolls.sort();
    assert_eq!(rolls, vec![Decimal::from(5), Decimal::from(25)]);
    let totals: (Decimal, Decimal, i64) = sqlx::query_as(
        "SELECT (SELECT received_quantity FROM purchase_order_line WHERE id = $1),
                sum(l.quantity), count(DISTINCT l.supply_inventory_id)
         FROM allocation_line l JOIN allocation_line_status s ON s.id = l.status_id
         WHERE s.active",
    )
    .bind(p.line)
    .fetch_one(&pool)
    .await?;
    assert_eq!(totals, (50.into(), 30.into(), 2));
    assert_eq!(lock_state(&pool, lock).await?.0, "rolled_over");
    Ok(())
}

struct Assembly {
    f: Fixture,
    product: Uuid,
    motor: Uuid,
    request: PostBuild,
}

async fn assembly(pool: &PgPool) -> sqlx::Result<Assembly> {
    let f = Fixture::new(pool.clone()).await?;
    let product = f.item("assembly").await?;
    let motor = f.item("motor").await?;
    let order = f.work_order("WO", product, 10, 0, 0, 4).await?;
    let input_line_id = f.work_order_input(order, 10, motor, 20, 0, 100).await?;
    let inventory_id = f.stock("motors", motor, 20).await?;
    let request = PostBuild {
        work_order_id: order.id,
        completed_quantity: 3.into(),
        uom_id: f.uom,
        location_id: f.site.bin,
        completed_at: at(2),
        consumptions: vec![Consumption {
            input_line_id,
            inventory_id,
            quantity: 6.into(),
            uom_id: f.uom,
        }],
    };
    Ok(Assembly {
        f,
        product,
        motor,
        request,
    })
}

async fn build_totals(pool: &PgPool) -> sqlx::Result<(Decimal, Decimal, Decimal, i64)> {
    sqlx::query_as(
        "SELECT w.built_quantity, l.consumed_quantity, i.quantity, (SELECT count(*) FROM inventory)
         FROM work_order w JOIN work_order_operation o ON o.work_order_id = w.id
         JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
         JOIN inventory i ON i.item_id = l.item_id",
    )
    .fetch_one(pool)
    .await
}

async fn assembly_with_lot(
    pool: &PgPool,
    status: &str,
    expiration_at: Option<DateTime<Utc>>,
) -> sqlx::Result<Assembly> {
    let a = assembly(pool).await?;
    sqlx::query(
        "WITH motors AS (
             INSERT INTO lot (item_id, status_id, expiration_at)
             VALUES ($1, (SELECT id FROM lot_status WHERE code = $2), $3)
             RETURNING id
         )
         UPDATE inventory SET lot_id = motors.id FROM motors WHERE inventory.id = $4",
    )
    .bind(a.motor)
    .bind(status)
    .bind(expiration_at)
    .bind(&a.request.consumptions[0].inventory_id)
    .execute(pool)
    .await?;
    Ok(a)
}

async fn posting_rows(pool: &PgPool) -> sqlx::Result<String> {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(
            (SELECT jsonb_agg(w ORDER BY id) FROM work_order w),
            (SELECT jsonb_agg(o ORDER BY id) FROM work_order_operation o),
            (SELECT jsonb_agg(l ORDER BY id) FROM work_order_operation_line l),
            (SELECT jsonb_agg(e ORDER BY id) FROM production_execution e),
            (SELECT jsonb_agg(o ORDER BY id) FROM production_execution_operation o),
            (SELECT jsonb_agg(i ORDER BY id) FROM inventory i),
            (SELECT jsonb_agg(a ORDER BY id) FROM allocation a),
            (SELECT jsonb_agg(l ORDER BY id) FROM allocation_line l),
            (SELECT jsonb_agg(r ORDER BY id) FROM receipt r),
            (SELECT jsonb_agg(l ORDER BY id) FROM receipt_line l)
         )::text",
    )
    .fetch_one(pool)
    .await
}

async fn rejected_lot_build(pool: &PgPool, request: PostBuild) -> TestResult {
    let before = posting_rows(pool).await?;
    let failed = post_build(pool, request).await;
    assert!(
        failed.as_ref().is_err_and(Error::is_insufficient_stock),
        "{failed:?}"
    );
    assert_eq!(posting_rows(pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_rejects_a_held_lot(pool: PgPool) -> TestResult {
    let a = assembly_with_lot(&pool, "hold", Some(at(4))).await?;
    rejected_lot_build(&pool, a.request).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_rejects_a_closed_lot(pool: PgPool) -> TestResult {
    let a = assembly_with_lot(&pool, "closed", Some(at(4))).await?;
    rejected_lot_build(&pool, a.request).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_uses_local_dates_for_lot_expiry(pool: PgPool) -> TestResult {
    let noon = at(2) + chrono::Duration::hours(12);
    let mut a = assembly_with_lot(&pool, "active", Some(noon)).await?;
    wamn_mrp::set_planning_timezone(&pool, "America/New_York").await?;

    // Both instants are on D2 UTC. Locally the build is on D1 and expiry is on D2.
    a.request.completed_at = at(2);
    post_build(&pool, a.request.clone()).await?;
    assert_eq!(
        build_totals(&pool).await?,
        (3.into(), 6.into(), 14.into(), 2)
    );

    // Midnight D3 UTC is still D2 locally, the same day as the noon UTC build.
    sqlx::query("UPDATE lot SET expiration_at = $1")
        .bind(at(3))
        .execute(&pool)
        .await?;
    a.request.completed_at = noon;
    rejected_lot_build(&pool, a.request).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_accepts_a_reserved_lot_without_expiry_until_held(pool: PgPool) -> TestResult {
    let a = assembly_with_lot(&pool, "active", None).await?;
    let c = &a.request.consumptions[0];
    let allocation = a.f.allocation("motors").await?;
    let lock =
        a.f.lock(
            allocation,
            10,
            a.motor,
            Supply::Inventory(&c.inventory_id),
            Demand::WorkInput(c.input_line_id),
            12,
        )
        .await?;
    post_build(&pool, a.request.clone()).await?;
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 12.into(), 6.into())
    );
    sqlx::query("UPDATE lot SET status_id = (SELECT id FROM lot_status WHERE code = 'hold')")
        .execute(&pool)
        .await?;
    rejected_lot_build(&pool, a.request).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_09_three_assemblies_consume_six_motors(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let result = post_build(&pool, a.request).await?;
    assert_eq!(
        build_totals(&pool).await?,
        (3.into(), 6.into(), 14.into(), 2)
    );
    assert_eq!(
        balances(&pool, &result.inventory_id).await?,
        (3.into(), 3.into())
    );
    let product: (Uuid, Uuid, Uuid) =
        sqlx::query_as("SELECT item_id, demand_pool_id, uom_id FROM inventory WHERE id = $1")
            .bind(result.inventory_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(product, (a.product, a.f.demand_pool, a.f.uom));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_moves_output_lock_and_consumes_input_lock_until_closed(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let f = &a.f;
    let so = f.sales_order("SO").await?;
    let sale = f.sales_line(so, 10, a.product, 3, 0, 5).await?;
    let allocation = f.allocation("build").await?;
    let output = f
        .lock(
            allocation,
            10,
            a.product,
            Supply::Work(a.request.work_order_id),
            Demand::Sales(sale, None),
            3,
        )
        .await?;
    let c = &a.request.consumptions[0];
    let input = f
        .lock(
            allocation,
            20,
            a.motor,
            Supply::Inventory(&c.inventory_id),
            Demand::WorkInput(c.input_line_id),
            10,
        )
        .await?;
    let result = post_build(&pool, a.request.clone()).await?;
    assert_eq!(result.rolled.len(), 1);
    assert_eq!(result.rolled[0].inbound_id, output);
    assert_eq!(lock_state(&pool, output).await?.0, "rolled_over");
    let moved: (String, Option<Uuid>, Uuid) = sqlx::query_as(
        "SELECT supply_inventory_id, origin_receipt_line_id, demand_sales_order_line_id
         FROM allocation_line WHERE id = $1",
    )
    .bind(result.rolled[0].on_hand_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(moved, (result.inventory_id, None, sale));
    assert_eq!(
        lock_state(&pool, input).await?,
        ("active".into(), 10.into(), 6.into())
    );
    let next = post_build(&pool, a.request).await?;
    assert!(next.rolled.is_empty(), "retired supply rolled twice");
    assert_eq!(
        lock_state(&pool, input).await?,
        ("closed".into(), 10.into(), 10.into())
    );
    assert_eq!(
        build_totals(&pool).await?,
        (6.into(), 12.into(), 8.into(), 3)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn overbuild_converts_output_and_actual_input_independently(pool: PgPool) -> TestResult {
    let mut a = assembly(&pool).await?;
    a.request.completed_quantity = 1.into();
    a.request.uom_id = a.f.case;
    a.request.consumptions[0].quantity = 1.into();
    a.request.consumptions[0].uom_id = a.f.case;
    let result = post_build(&pool, a.request).await?;
    assert_eq!(
        balances(&pool, &result.inventory_id).await?,
        (12.into(), 12.into())
    );
    assert_eq!(
        build_totals(&pool).await?,
        (12.into(), 12.into(), 8.into(), 2)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_rejects_inexact_output_and_input_movements(pool: PgPool) -> TestResult {
    let mut a = assembly(&pool).await?;
    a.request.completed_quantity = 1.into();
    a.request.consumptions[0].quantity = 1.into();
    // Change just one destination unit at a time in this single-order fixture.
    for sql in [
        "UPDATE work_order SET uom_id = $1",
        "UPDATE item SET stock_uom_id = $1",
        "UPDATE work_order_operation_line SET uom_id = $1",
        "UPDATE inventory SET uom_id = $1",
    ] {
        sqlx::query(sql).bind(a.f.case).execute(&pool).await?;
        let failed = post_build(&pool, a.request.clone()).await;
        assert!(
            failed.as_ref().is_err_and(Error::is_invalid_quantity),
            "{sql} gave {failed:?}"
        );
        assert_eq!(
            build_totals(&pool).await?,
            (0.into(), 0.into(), 20.into(), 1)
        );
        sqlx::query(sql).bind(a.f.uom).execute(&pool).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_rejects_inexact_consumption_total_on_one_inventory_row(pool: PgPool) -> TestResult {
    check_inexact_consumption_total(&pool, false).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_rejects_inexact_consumption_total_across_inventory_rows(pool: PgPool) -> TestResult {
    check_inexact_consumption_total(&pool, true).await
}

async fn check_inexact_consumption_total(pool: &PgPool, separate_stock: bool) -> TestResult {
    let mut a = assembly(pool).await?;
    sqlx::query("UPDATE inventory SET quantity = 11 WHERE id = $1")
        .bind(&a.request.consumptions[0].inventory_id)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 1e-28 WHERE id = $1")
        .bind(a.f.case)
        .execute(pool)
        .await?;

    // Both movements are exact. Their sum of 10 + 1e-28 cannot fit Decimal.
    a.request.consumptions[0].quantity = Decimal::TEN;
    let mut tiny = a.request.consumptions[0].clone();
    tiny.quantity = Decimal::ONE;
    tiny.uom_id = a.f.case;
    let mut expected = vec![Decimal::from(11)];
    if separate_stock {
        // Each withdrawal now fits its stock unit. Only the input total fails.
        a.f.uom = a.f.case;
        tiny.inventory_id = a.f.stock("tiny", a.motor, 1).await?;
        expected.push(Decimal::ONE);
    }
    a.request.consumptions.push(tiny);
    let result = post_build(pool, a.request).await;
    let stored: (Decimal, Decimal, Vec<Decimal>) = sqlx::query_as(
        "SELECT built_quantity, consumed_quantity, ARRAY(SELECT quantity FROM inventory ORDER BY id)
         FROM work_order CROSS JOIN work_order_operation_line",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(
        stored,
        (Decimal::ZERO, Decimal::ZERO, expected),
        "{result:?}"
    );
    assert!(
        result.as_ref().is_err_and(Error::is_invalid_quantity),
        "{result:?}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_combines_one_and_eleven_pieces_from_separate_stock_into_one_case(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let product = f.item("assembly").await?;
    let motor = f.item("motor").await?;
    let order = f.work_order("WO", product, 1, 0, 0, 4).await?;
    let input = cases.work_order_input(order, 10, motor, 1, 0, 100).await?;
    let allocation = f.allocation("motors").await?;
    let mut consumptions = Vec::new();
    let mut withdrawals = Vec::new();
    for (label, pieces) in [("A", 1), ("B", 11)] {
        let stock = f.stock(label, motor, pieces).await?;
        let lock = f
            .lock(
                allocation,
                pieces,
                motor,
                Supply::Inventory(&stock),
                Demand::WorkInput(input),
                pieces,
            )
            .await?;
        withdrawals.push((stock.clone(), lock, Decimal::from(pieces)));
        consumptions.push(Consumption {
            input_line_id: input,
            inventory_id: stock,
            quantity: pieces.into(),
            uom_id: f.uom,
        });
    }

    post_build(
        &pool,
        PostBuild {
            work_order_id: order.id,
            completed_quantity: Decimal::ONE,
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: at(2),
            consumptions,
        },
    )
    .await?;
    let used: Decimal =
        sqlx::query_scalar("SELECT consumed_quantity FROM work_order_operation_line WHERE id = $1")
            .bind(input)
            .fetch_one(&pool)
            .await?;
    assert_eq!(used, Decimal::ONE);
    for (stock, lock, pieces) in withdrawals {
        assert_eq!(balances(&pool, &stock).await?, (0.into(), 0.into()));
        assert_eq!(
            lock_state(&pool, lock).await?,
            ("closed".into(), pieces, pieces)
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_groups_mixed_consumptions_before_unit_conversion_in_either_order(
    pool: PgPool,
) -> TestResult {
    for (label, reverse) in [("forward", false), ("reverse", true)] {
        let f = Fixture::named(pool.clone(), label).await?;
        let mut cases = f.clone();
        cases.uom = f.case;
        let product = f.item("assembly").await?;
        let motor = f.item("motor").await?;
        let order = f.work_order("WO", product, 10, 0, 0, 4).await?;
        let input = cases.work_order_input(order, 10, motor, 2, 0, 100).await?;
        let boxed = cases.stock("boxed", motor, 2).await?;
        let loose = f.stock("loose", motor, 6).await?;
        let allocation = f.allocation("motors").await?;
        let lock = cases
            .lock(
                allocation,
                10,
                motor,
                Supply::Inventory(&boxed),
                Demand::WorkInput(input),
                1,
            )
            .await?;
        // One and five pieces separately cannot be expressed in cases of twelve.
        let mut consumptions = vec![
            Consumption {
                input_line_id: input,
                inventory_id: boxed.clone(),
                quantity: 1.into(),
                uom_id: f.uom,
            },
            Consumption {
                input_line_id: input,
                inventory_id: loose.clone(),
                quantity: 6.into(),
                uom_id: f.uom,
            },
            Consumption {
                input_line_id: input,
                inventory_id: boxed.clone(),
                quantity: 5.into(),
                uom_id: f.uom,
            },
            Consumption {
                input_line_id: input,
                inventory_id: boxed.clone(),
                quantity: Decimal::new(5, 1),
                uom_id: f.case,
            },
        ];
        if reverse {
            consumptions.reverse();
        }
        let request = PostBuild {
            work_order_id: order.id,
            completed_quantity: 3.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: at(2),
            consumptions,
        };
        let result = post_build(&pool, request).await?;
        assert_eq!(
            balances(&pool, &result.inventory_id).await?,
            (3.into(), 3.into())
        );
        assert_eq!(balances(&pool, &boxed).await?, (12.into(), 12.into()));
        assert_eq!(balances(&pool, &loose).await?, (0.into(), 0.into()));
        assert_eq!(
            lock_state(&pool, lock).await?,
            ("closed".into(), 1.into(), 1.into())
        );
        let used: Decimal = sqlx::query_scalar(
            "SELECT consumed_quantity FROM work_order_operation_line WHERE id = $1",
        )
        .bind(input)
        .fetch_one(&pool)
        .await?;
        assert_eq!(used, Decimal::new(15, 1));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_cannot_consume_its_own_new_inventory_identity(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("rework").await?;
    let order = f.work_order("WO", item, 3, 0, 0, 4).await?;
    let input_line_id = f.work_order_input(order, 10, item, 1, 0, 100).await?;
    let next: String = sqlx::query_scalar(
        "SELECT 'INV' || (last_value + CASE WHEN is_called THEN 1 ELSE 0 END)
         FROM inventory_id_seq",
    )
    .fetch_one(&pool)
    .await?;
    let request = PostBuild {
        work_order_id: order.id,
        completed_quantity: 3.into(),
        uom_id: f.uom,
        location_id: f.site.bin,
        completed_at: at(2),
        consumptions: vec![Consumption {
            input_line_id,
            inventory_id: next.clone(),
            quantity: 1.into(),
            uom_id: f.uom,
        }],
    };
    let failed = post_build(&pool, request.clone()).await;
    assert!(
        failed.as_ref().is_err_and(Error::is_unknown_id),
        "{failed:?}"
    );
    let balances: (Decimal, Decimal, i64) = sqlx::query_as(
        "SELECT built_quantity, consumed_quantity, (SELECT count(*) FROM inventory)
         FROM work_order CROSS JOIN work_order_operation_line",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(balances, (0.into(), 0.into(), 0));
    // The failed call must not even advance the output sequence.
    let result = post_build(
        &pool,
        PostBuild {
            consumptions: vec![],
            ..request
        },
    )
    .await?;
    assert_eq!(result.inventory_id, next);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_build_rolls_back_output_and_prior_consumption(pool: PgPool) -> TestResult {
    let mut a = assembly(&pool).await?;
    let mut extra = a.request.consumptions[0].clone();
    extra.quantity = 15.into();
    a.request.consumptions.push(extra);
    let failed = post_build(&pool, a.request.clone()).await;
    assert!(
        failed.as_ref().is_err_and(Error::is_insufficient_stock),
        "{failed:?}"
    );
    assert_eq!(
        build_totals(&pool).await?,
        (0.into(), 0.into(), 20.into(), 1)
    );

    let wrong = a.f.stock("wrong", a.product, 20).await?;
    a.request.consumptions[1].inventory_id = wrong;
    let failed = post_build(&pool, a.request).await;
    assert!(
        failed.as_ref().is_err_and(Error::is_wrong_item),
        "{failed:?}"
    );
    assert_eq!(
        build_totals(&pool).await?,
        (0.into(), 0.into(), 20.into(), 2)
    );
    Ok(())
}

// A, B and C reserve 10, 1e-28 and 9e-28 base units. Their sum fits
// Decimal exactly, but the intermediate sum of A and B does not.
async fn reserve_mixed_scales(
    f: &Fixture,
    item: Uuid,
    supply: Supply<'_>,
    demand: Demand,
    label: &str,
    ids: [u128; 3],
) -> sqlx::Result<()> {
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 1e-28 WHERE id = $1")
        .bind(f.case)
        .execute(&f.pool)
        .await?;
    let allocation = f.allocation(label).await?;
    for (id, (line, qty, unit)) in
        ids.into_iter()
            .zip([(1, 10, f.uom), (2, 1, f.case), (3, 9, f.case)])
    {
        let lock = f.lock(allocation, line, item, supply, demand, qty).await?;
        sqlx::query("UPDATE allocation_line SET id = $2, uom_id = $3 WHERE id = $1")
            .bind(lock)
            .bind(Uuid::from_u128(id))
            .bind(unit)
            .execute(&f.pool)
            .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stock_reservation_total_is_independent_of_allocation_id_order(pool: PgPool) -> TestResult {
    let mut a = assembly(&pool).await?;
    let f = &a.f;
    let sales = f.sales_order("SO").await?;
    a.request.completed_quantity = 1.into();
    a.request.consumptions[0].quantity = 1.into();
    for (line, label, ids) in [(1, "BCA", [3, 1, 2]), (2, "ABC", [4, 5, 6])] {
        let stock = f.stock(label, a.motor, 12).await?;
        let sale = f.sales_line(sales, line, a.motor, 11, 0, 5).await?;
        reserve_mixed_scales(
            f,
            a.motor,
            Supply::Inventory(&stock),
            Demand::Sales(sale, None),
            label,
            ids,
        )
        .await?;
        a.request.consumptions[0].inventory_id = stock.clone();
        post_build(&pool, a.request.clone())
            .await
            .map_err(|e| format!("order {label}: {e}"))?;
        // A second withdrawal would leave 10, short by exactly 1e-27.
        assert!(
            post_build(&pool, a.request.clone())
                .await
                .is_err_and(|e| e.is_insufficient_stock()),
            "order {label} lost the fractional reservations"
        );
        let remaining: Decimal = sqlx::query_scalar("SELECT quantity FROM inventory WHERE id = $1")
            .bind(stock)
            .fetch_one(&pool)
            .await?;
        assert_eq!(remaining, Decimal::from(11), "order {label}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn receipt_checks_the_exact_reservation_total_on_another_release(pool: PgPool) -> TestResult {
    let (p, early, late) = two_releases(&pool, 11).await?;
    let sale = p.f.sales_line(p.sales, 1, p.item, 11, 0, 5).await?;
    reserve_mixed_scales(
        &p.f,
        p.item,
        Supply::Purchase(p.line, Some(late)),
        Demand::Sales(sale, None),
        "ABC",
        [1, 2, 3],
    )
    .await?;
    let mut receipt = p.receipt(1);
    receipt.release_id = Some(early);
    // Displacing one unnamed unit onto the later release would leave only 10.
    receive_po_line(&pool, p.receipt(1)).await?;
    assert!(
        receive_po_line(&pool, receipt.clone())
            .await
            .is_err_and(|e| e.is_overallocated_release())
    );
    receipt.quantity = Decimal::new(5, 1);
    assert!(receive_po_line(&pool, receipt).await?.rolled.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_checks_the_exact_reservation_total_on_the_input(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let stock = a.f.stock("reserved", a.motor, 11).await?;
    reserve_mixed_scales(
        &a.f,
        a.motor,
        Supply::Inventory(&stock),
        Demand::WorkInput(a.request.consumptions[0].input_line_id),
        "ABC",
        [1, 2, 3],
    )
    .await?;
    let mut request = a.request;
    post_build(&pool, request.clone()).await?;
    // Reducing the remaining requirement from 14 to 10 would strand 1e-27.
    request.consumptions[0].quantity = 4.into();
    assert!(
        post_build(&pool, request)
            .await
            .is_err_and(|e| e.is_overallocated_input())
    );
    Ok(())
}

async fn high_precision_reservation(
    pool: &PgPool,
    quantity: i32,
) -> sqlx::Result<(Purchase, Uuid)> {
    let mut p = purchase(pool).await?;
    sqlx::query(
        "UPDATE unit_of_measure SET conversion_rate = 1.0000000000000000000000000001 WHERE id = $1",
    )
    .bind(p.f.case)
    .execute(pool)
    .await?;
    let base = p.f.uom;
    p.f.uom = p.f.case;
    let lock = p.reserve(10, quantity, 3, None).await?;
    p.f.uom = base;
    Ok((p, lock))
}

async fn rejected_split(pool: &PgPool, request: ReceivePoLine, lock: Uuid) -> TestResult {
    let before = lock_state(pool, lock).await?;
    rejected_receipt(pool, request, |error| {
        let message = error.to_string();
        assert!(
            message.contains("test-reserve-10") && message.contains(&lock.to_string()),
            "expected original allocation line test-reserve-10 ({lock}), got {error}"
        );
        error.is_invalid_quantity()
    })
    .await?;
    assert_eq!(lock_state(pool, lock).await?, before);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM allocation_line")
        .fetch_one(pool)
        .await?;
    assert_eq!(count, 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn partial_rollover_rejects_a_rounded_product_on_the_original_line(
    pool: PgPool,
) -> TestResult {
    let (p, lock) = high_precision_reservation(&pool, 1).await?;
    let mut receipt = p.receipt(1);
    receipt.quantity = Decimal::new(1, 1);
    rejected_split(&pool, receipt, lock).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn partial_rollover_rejects_an_inexact_remaining_reservation(pool: PgPool) -> TestResult {
    // Ten units and one unit convert exactly. Nine need a 29-digit
    // mantissa larger than Decimal can store.
    let (p, lock) = high_precision_reservation(&pool, 10).await?;
    sqlx::query("UPDATE purchase_order_line SET uom_id = $1 WHERE id = $2")
        .bind(p.f.case)
        .bind(p.line)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item SET stock_uom_id = $1 WHERE id = $2")
        .bind(p.f.case)
        .bind(p.item)
        .execute(&pool)
        .await?;
    let mut receipt = p.receipt(1);
    receipt.uom_id = p.f.case;
    rejected_split(&pool, receipt, lock).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_case_reservation_splits_only_at_representable_quantities(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let mut cases = p.f.clone();
    cases.uom = cases.case;
    let sale = cases.sales_line(p.sales, 10, p.item, 1, 0, 6).await?;
    let lock = cases
        .lock(
            p.allocation,
            10,
            p.item,
            Supply::Purchase(p.line, None),
            Demand::Sales(sale, None),
            1,
        )
        .await?;
    rejected_receipt(&pool, p.receipt(2), Error::is_invalid_quantity).await?;
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 1.into(), 0.into())
    );
    let result = receive_po_line(&pool, p.receipt(6)).await?;
    let half = Decimal::new(5, 1);
    assert_eq!(result.rolled[0].quantity, half);
    assert_eq!(result.rolled[0].uom_id, cases.case);
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), half, 0.into())
    );
    Ok(())
}

async fn check_undated_rollover(p: &Purchase, demand: Demand) -> TestResult {
    let pool = &p.f.pool;
    sqlx::query("UPDATE purchase_order_line SET ordered_quantity = 2 WHERE id = $1")
        .bind(p.line)
        .execute(pool)
        .await?;
    let dated = p.reserve(10, 1, 5, None).await?;
    let undated =
        p.f.lock(
            p.allocation,
            20,
            p.item,
            Supply::Purchase(p.line, None),
            demand,
            1,
        )
        .await?;

    let mut receipt = p.receipt(1);
    receipt.receipt_at = at(0);
    let result = receive_po_line(pool, receipt).await?;
    assert_eq!(result.rolled.len(), 1);
    assert_eq!(
        lock_state(pool, undated).await?.0,
        "rolled_over",
        "undated demand must receive the D0 stock before the D5 sale"
    );
    assert_eq!(result.rolled[0].inbound_id, undated);
    assert_eq!(lock_state(pool, dated).await?.0, "active");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rollover_uses_posting_date_for_an_undated_sale(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let sale = p.f.sales_line(p.sales, 20, p.item, 1, 0, 0).await?;
    sqlx::query(
        "UPDATE sales_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(sale)
    .execute(&pool)
    .await?;
    check_undated_rollover(&p, Demand::Sales(sale, None)).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn rollover_uses_posting_date_for_an_undated_transfer_dispatch(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let mut dest = p.f.clone();
    dest.site = p.f.site("remote", p.f.site.subsidiary, 127).await?;
    let transfer = dest.transfer_order("TO", p.f.site.id, 0, 8).await?;
    sqlx::query("UPDATE transfer_order SET dispatch_at = NULL WHERE id = $1")
        .bind(transfer)
        .execute(&pool)
        .await?;
    let line = dest.transfer_line(transfer, 10, p.item, 1, 0, 0).await?;
    check_undated_rollover(&p, Demand::Transfer(line)).await
}

async fn reserve_input_without_operation_start(p: &Purchase) -> sqlx::Result<(Uuid, Uuid)> {
    let assembly = p.f.item("assembly").await?;
    let wo = p.f.work_order("WO", assembly, 5, 0, 1, 6).await?;
    sqlx::query("UPDATE work_order_operation SET planned_start_at = NULL WHERE id = $1")
        .bind(wo.operation)
        .execute(&p.f.pool)
        .await?;
    let input = p.f.work_order_input(wo, 10, p.item, 5, 0, 100).await?;
    let work =
        p.f.lock(
            p.allocation,
            20,
            p.item,
            Supply::Purchase(p.line, None),
            Demand::WorkInput(input),
            5,
        )
        .await?;
    Ok((wo.id, work))
}

#[sqlx::test(migrations = "../../migrations")]
async fn rollover_uses_work_order_start_when_operation_start_is_missing(
    pool: PgPool,
) -> TestResult {
    let p = purchase(&pool).await?;
    let sale = p.reserve(10, 5, 3, None).await?;
    let (_, work) = reserve_input_without_operation_start(&p).await?;
    // Receive after both needs so the posting date cannot stand in for the job start.
    let mut receipt = p.receipt(5);
    receipt.receipt_at = at(4);
    let result = receive_po_line(&pool, receipt).await?;
    assert_eq!(result.rolled.len(), 1);
    assert_eq!(
        result.rolled[0].inbound_id, work,
        "the D1 work order input must roll before the D3 sale"
    );
    assert_eq!(result.rolled[0].quantity, 5.into());
    assert_eq!(lock_state(&pool, sale).await?.0, "active");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rollover_uses_local_posting_date_when_both_starts_are_missing(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    wamn_mrp::set_planning_timezone(&pool, "America/New_York").await?;
    let sale = p.reserve(10, 5, 3, None).await?;
    let (job, work) = reserve_input_without_operation_start(&p).await?;
    sqlx::query("UPDATE work_order SET planned_start_at = NULL WHERE id = $1")
        .bind(job)
        .execute(&pool)
        .await?;
    // Midnight and noon UTC fall on D2 and D3 locally. The older sale wins a UTC tie.
    sqlx::query("UPDATE sales_order_line SET promised_at = $1 WHERE sales_order_id = $2")
        .bind(at(3) + chrono::Duration::hours(12))
        .bind(p.sales)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE allocation_line SET created_at = $2 WHERE id = $1")
        .bind(sale)
        .bind(at(-1))
        .execute(&pool)
        .await?;
    let mut receipt = p.receipt(5);
    receipt.receipt_at = at(3);
    let result = receive_po_line(&pool, receipt).await?;
    assert_eq!(result.rolled.len(), 1);
    assert_eq!(result.rolled[0].inbound_id, work);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rollover_prioritizes_dispatch_operation_and_sales_release_dates(
    pool: PgPool,
) -> TestResult {
    let p = purchase(&pool).await?;
    let f = &p.f;
    let source = Supply::Purchase(p.line, None);
    let sale = f.sales_line(p.sales, 10, p.item, 10, 0, 2).await?;
    let release = f.sales_release(sale, 1, 10, 6).await?;
    let sales_lock = f
        .lock(
            p.allocation,
            10,
            p.item,
            source,
            Demand::Sales(sale, Some(release)),
            10,
        )
        .await?;

    let assembly = f.item("assembly").await?;
    let wo = f.work_order("WO", assembly, 10, 0, 5, 9).await?;
    let input = f.work_order_input(wo, 10, p.item, 10, 0, 100).await?;
    let input_lock = f
        .lock(
            p.allocation,
            20,
            p.item,
            source,
            Demand::WorkInput(input),
            10,
        )
        .await?;

    let mut dest = f.clone();
    dest.site = f.site("remote", f.site.subsidiary, 127).await?;
    let transfer = dest.transfer_order("TO", f.site.id, 4, 8).await?;
    let dispatch = dest.transfer_line(transfer, 10, p.item, 10, 0, 0).await?;
    let dispatch_lock = f
        .lock(
            p.allocation,
            30,
            p.item,
            source,
            Demand::Transfer(dispatch),
            10,
        )
        .await?;

    let result = receive_po_line(&pool, p.receipt(25)).await?;
    let moved: Vec<_> = result
        .rolled
        .iter()
        .map(|r| (r.inbound_id, r.quantity))
        .collect();
    assert_eq!(
        moved,
        vec![
            (dispatch_lock, 10.into()),
            (input_lock, 10.into()),
            (sales_lock, 5.into())
        ]
    );
    let targets: (Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT t.demand_transfer_order_line_id, w.demand_work_order_operation_line_id,
                s.demand_sales_order_line_release_id
         FROM allocation_line t, allocation_line w, allocation_line s
         WHERE t.id = $1 AND w.id = $2 AND s.id = $3",
    )
    .bind(result.rolled[0].on_hand_id)
    .bind(result.rolled[1].on_hand_id)
    .bind(result.rolled[2].on_hand_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(targets, (dispatch, input, release));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_checks_allocation_units_on_remaining_input_and_inventory(
    pool: PgPool,
) -> TestResult {
    let a = assembly(&pool).await?;
    let input = &a.request.consumptions[0];
    let po =
        a.f.purchase_line(a.f.purchase_order("po").await?, 1, a.motor, 1, 0, 1)
            .await?;
    let sale =
        a.f.sales_line(a.f.sales_order("so").await?, 1, a.motor, 1, 0, 1)
            .await?;
    let mut wrong = a.f.clone();
    wrong.uom = a.f.units("weight").await?.0;
    let header = a.f.allocation("lock").await?;
    for (number, supply, demand) in [
        (
            1,
            Supply::Purchase(po, None),
            Demand::WorkInput(input.input_line_id),
        ),
        (
            2,
            Supply::Inventory(&input.inventory_id),
            Demand::Sales(sale, None),
        ),
        (
            3,
            Supply::Inventory(&input.inventory_id),
            Demand::WorkInput(input.input_line_id),
        ),
    ] {
        let lock = wrong
            .lock(header, number, a.motor, supply, demand, 1)
            .await?;
        let err = post_build(&pool, a.request.clone())
            .await
            .err()
            .ok_or("invalid allocation accepted")?;
        assert!(
            err.is_wrong_uom() && err.to_string().contains(&lock.to_string()),
            "{err}"
        );
        sqlx::query("DELETE FROM allocation_line WHERE id = $1")
            .bind(lock)
            .execute(&pool)
            .await?;
    }
    assert_eq!(
        build_totals(&pool).await?,
        (0.into(), 0.into(), 20.into(), 1)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_rejects_reservations_above_remaining_input(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let product = f.item("assembly").await?;
    let motor = f.item("motor").await?;
    let order = f.work_order("WO", product, 10, 0, 0, 4).await?;
    let input = f.work_order_input(order, 10, motor, 10, 0, 100).await?;
    let reserved = f.stock("A", motor, 10).await?;
    let free = f.stock("B", motor, 6).await?;
    let lock = f
        .lock(
            f.allocation("motors").await?,
            10,
            motor,
            Supply::Inventory(&reserved),
            Demand::WorkInput(input),
            10,
        )
        .await?;
    let mut request = PostBuild {
        work_order_id: order.id,
        completed_quantity: 6.into(),
        uom_id: f.uom,
        location_id: f.site.bin,
        completed_at: at(2),
        consumptions: vec![Consumption {
            input_line_id: input,
            inventory_id: free.clone(),
            quantity: 6.into(),
            uom_id: f.uom,
        }],
    };
    let Err(error) = post_build(&pool, request.clone()).await else {
        return Err("build left 10 motors reserved for 4 remaining inputs".into());
    };
    assert!(error.is_overallocated_input(), "{error}");
    assert!(error.to_string().contains("test-WO-10-10"), "{error}");
    assert!(error.to_string().contains(&input.to_string()), "{error}");
    let totals: (Decimal, Decimal, i64) = sqlx::query_as(
        "SELECT built_quantity, consumed_quantity, (SELECT count(*) FROM inventory)
         FROM work_order CROSS JOIN work_order_operation_line",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(totals, (0.into(), 0.into(), 2));
    assert_eq!(balances(&pool, &reserved).await?, (10.into(), 0.into()));
    assert_eq!(balances(&pool, &free).await?, (6.into(), 6.into()));
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 10.into(), 0.into())
    );

    request.consumptions[0].inventory_id = reserved.clone();
    post_build(&pool, request).await?;
    assert_eq!(balances(&pool, &reserved).await?, (4.into(), 0.into()));
    assert_eq!(balances(&pool, &free).await?, (6.into(), 6.into()));
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 10.into(), 6.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn build_preserves_stock_reserved_for_another_demand(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    let f = &a.f;
    let so = f.sales_order("SO").await?;
    let sale = f.sales_line(so, 10, a.motor, 15, 0, 5).await?;
    let allocation = f.allocation("other").await?;
    let stock = &a.request.consumptions[0].inventory_id;
    let lock = f
        .lock(
            allocation,
            10,
            a.motor,
            Supply::Inventory(stock),
            Demand::Sales(sale, None),
            15,
        )
        .await?;
    let failed = post_build(&pool, a.request).await;
    assert!(
        failed.as_ref().is_err_and(Error::is_insufficient_stock),
        "{failed:?}"
    );
    assert_eq!(
        build_totals(&pool).await?,
        (0.into(), 0.into(), 20.into(), 1)
    );
    assert_eq!(
        lock_state(&pool, lock).await?,
        ("active".into(), 15.into(), 0.into())
    );
    Ok(())
}

async fn set_whole_units(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = true")
        .execute(pool)
        .await?;
    Ok(())
}

/// Checks a refusal by its text and that it changes no row.
async fn refused_fraction<T: std::fmt::Debug>(
    pool: &PgPool,
    before: &str,
    result: Result<T, Error>,
    text: &str,
) -> TestResult {
    assert!(
        result.as_ref().is_err_and(Error::is_fraction),
        "unexpected result {result:?}"
    );
    let message = result.err().map(|e| e.to_string()).unwrap_or_default();
    assert_eq!(message.lines().next(), Some(text));
    assert_eq!(posting_rows(pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_receipt_of_a_whole_item_can_use_half_a_dozen_but_no_fraction(
    pool: PgPool,
) -> TestResult {
    let p = purchase(&pool).await?;
    set_whole_units(&pool).await?;
    let before = posting_rows(&pool).await?;
    let mut request = p.receipt(1);
    request.quantity = Decimal::new(25, 1);
    let result = receive_po_line(&pool, request.clone()).await;
    let text = "quantity: test-PO-10 has 2.5 test-units-each, but item test-motor has whole units.";
    refused_fraction(&pool, &before, result, text).await?;
    request.uom_id = p.f.case;
    request.quantity = Decimal::new(3, 1);
    let result = receive_po_line(&pool, request.clone()).await;
    let text = "quantity: test-PO-10 has 0.3 test-units-case, which is 3.6 test-units-each, \
                but item test-motor has whole units.";
    refused_fraction(&pool, &before, result, text).await?;
    let line: Decimal = sqlx::query_scalar("SELECT received_quantity FROM purchase_order_line")
        .fetch_one(&pool)
        .await?;
    assert_eq!(line, Decimal::ZERO);

    request.quantity = Decimal::new(5, 1);
    let posted = receive_po_line(&pool, request).await?;
    assert_eq!(
        balances(&pool, &posted.inventory_id).await?,
        (6.into(), 6.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_build_of_whole_items_refuses_each_fraction(pool: PgPool) -> TestResult {
    let a = assembly(&pool).await?;
    set_whole_units(&pool).await?;
    let before = posting_rows(&pool).await?;
    let mut request = a.request.clone();
    request.completed_quantity = Decimal::new(15, 1);
    let text = "completed_quantity: test-WO has 1.5 test-units-each, \
                but item test-assembly has whole units.";
    let result = post_build(&pool, request).await;
    refused_fraction(&pool, &before, result, text).await?;
    let mut request = a.request.clone();
    request.consumptions[0].quantity = Decimal::new(7, 2);
    let text = "consumed_quantity: test-WO-10-10 has 0.07 test-units-each, \
                but item test-motor has whole units.";
    let result = post_build(&pool, request).await;
    refused_fraction(&pool, &before, result, text).await?;
    post_build(&pool, a.request).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_change_of_the_unit_type_waits_for_a_running_receipt(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let mut request = p.receipt(1);
    request.quantity = Decimal::new(25, 1);
    // The receipt writes its header after it read the unit type.
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE receipt IN SHARE MODE")
        .execute(&mut *blocker)
        .await?;
    let posting = tokio::spawn({
        let pool = pool.clone();
        async move { receive_po_line(&pool, request).await }
    });
    wait_for_locks(&pool, 1).await?;
    let change = tokio::spawn({
        let pool = pool.clone();
        async move { set_whole_units(&pool).await }
    });
    wait_for_locks(&pool, 2).await?;
    blocker.rollback().await?;
    posting.await??;
    change.await??;
    Ok(())
}

async fn wait_for_locks(pool: &PgPool, expected: i64) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await?;
            if waiting == expected {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rollover_uses_the_requested_sales_date(pool: PgPool) -> TestResult {
    let p = purchase(&pool).await?;
    let first = p.reserve(10, 5, 10, None).await?;
    p.reserve(20, 5, 12, None).await?;
    sqlx::query("UPDATE sales_order_line SET promised_at=$1 WHERE line_number=10")
        .bind(at(14))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE system_setting SET sales_date='requested'")
        .execute(&pool)
        .await?;
    let result = receive_po_line(&pool, p.receipt(5)).await?;
    assert_eq!(result.rolled.len(), 1);
    assert_eq!(result.rolled[0].inbound_id, first);
    Ok(())
}
