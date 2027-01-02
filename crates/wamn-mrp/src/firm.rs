//! Idempotent firming of planned orders under the publication lock.
//!
//! A published plan represents one consistent snapshot. A planner explicitly
//! firms a planned order from that snapshot without rechecking live demand.
//! Regeneration in the next run reflects operational changes after publication.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{Error, control, error, whole_units};

/// A firm planned order and the outcome of the call that returned it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct FirmPlannedOrder {
    /// Durable firm planned order identifier.
    pub id: Uuid,
    /// Run that planned this lot.
    pub origin_run_id: Uuid,
    /// Snapshot instant of the originating run, absent for an older claim without a saved date.
    pub origin_snapshot_at: Option<DateTime<Utc>>,
    /// Original planned order ID.
    pub origin_planned_order_id: Uuid,
    /// Item to receive.
    pub item_id: Uuid,
    /// Receiving site.
    pub site_location_id: Uuid,
    /// Demand pool that owns the receipt.
    pub demand_pool_id: Uuid,
    /// Source selected by the planning run.
    pub item_source_id: Uuid,
    /// Order type (`purchase`, `work` or `transfer`).
    pub order_type: String,
    /// Whether the transfer crosses subsidiaries.
    pub intercompany: bool,
    /// Supplier for a purchase.
    pub vendor_id: Option<Uuid>,
    /// Dispatch site for a transfer.
    pub src_site_location_id: Option<Uuid>,
    /// Bill of materials for a work order.
    pub bom_id: Option<Uuid>,
    /// BOM revision selected by the planning run.
    pub bom_revision_id: Option<Uuid>,
    /// Expected good units in the item's family base unit.
    pub quantity: Decimal,
    /// Units started, equal to the good units for purchases and transfers.
    pub start_qty: Decimal,
    /// Attainable release date.
    pub release_date: NaiveDate,
    /// Nominal receipt date.
    pub receipt_date: NaiveDate,
    /// Nominal availability after receipt processing.
    pub available_date: NaiveDate,
    /// Original start date in MRP.
    pub mrp_start_date: Option<NaiveDate>,
    /// Original due date in MRP.
    pub mrp_due_date: Option<NaiveDate>,
    /// Current firm planned order status (`firmed`, `converted` or `cancelled`).
    pub status: String,
    /// Purchase order created on conversion.
    pub converted_purchase_order_id: Option<Uuid>,
    /// Work order created on conversion.
    pub converted_work_order_id: Option<Uuid>,
    /// Transfer order created on conversion.
    pub converted_transfer_order_id: Option<Uuid>,
    /// True only for the call that claimed the planned order or firmed it again.
    pub created: bool,
}

/// Firms a planned order or returns the firm order of an earlier call.
///
/// The planner chooses a planned order from the authoritative plan's consistent
/// snapshot. Firming freezes its quantities without reading live demand
/// or requiring a parent planned order to be firmed first. The next run regenerates
/// the plan to reflect operational changes since publication.
///
/// Retries return the original firm planned order even after the run is superseded
/// or removed. Only the snapshot timestamp depends on retaining that run.
///
/// If the firm planned order is cancelled, the call firms the same row again. It keeps
/// its ID, lines and hours. This has the same conditions as a first claim.
///
/// # Errors
///
/// A first claim or a new firming can fail with [an unknown ID](Error::is_unknown_id) or
/// [a stale planned order](Error::is_stale_planned_order). It also fails with
/// [a fractional plan](Error::is_fractional_plan) if the item or one of its parts got whole
/// units after the run. Database failures also propagate.
pub async fn firm_planned_order(
    pool: &PgPool,
    planned_order_id: Uuid,
) -> Result<FirmPlannedOrder, Error> {
    // A waiter must see the previous holder's claim in its next statement.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let authority: Option<Uuid> = sqlx::query_scalar(
        "SELECT authoritative_run_id FROM mrp_planning_control WHERE singleton_key FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await?;
    let mut orders = firm_in_transaction(&mut tx, authority, &[planned_order_id]).await?;
    tx.commit().await?;
    Ok(orders.remove(0))
}

/// Firms a set under the caller's MRP control lock.
///
/// Pass the authoritative run ID from the locked row. Roll back on any error.
pub async fn firm_in_transaction(
    db: &mut PgConnection,
    authority: Option<Uuid>,
    ids: &[Uuid],
) -> Result<Vec<FirmPlannedOrder>, Error> {
    let mut orders = sqlx::query_as::<_, FirmPlannedOrder>(
        "SELECT c.*, false AS created
         FROM mrp_firm_planned_order c
         WHERE c.origin_planned_order_id = ANY($1) ORDER BY c.id FOR NO KEY UPDATE OF c",
    )
    .bind(ids)
    .fetch_all(&mut *db)
    .await?;
    let mut pending: std::collections::BTreeSet<_> = ids.iter().copied().collect();
    orders.retain(|order| {
        if order.status == "cancelled" {
            return false;
        }
        pending.remove(&order.origin_planned_order_id);
        true
    });
    if pending.is_empty() {
        return Ok(orders);
    }
    let ids: Vec<_> = pending.into_iter().collect();
    let invalid: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT i.id,p.mrp_run_id FROM unnest($1::uuid[]) i(id)
         LEFT JOIN mrp_planned_order p ON p.id=i.id
         WHERE p.id IS NULL OR p.mrp_run_id IS DISTINCT FROM $2 ORDER BY i.id LIMIT 1",
    )
    .bind(&ids)
    .bind(authority)
    .fetch_optional(&mut *db)
    .await?;
    if let Some((id, run)) = invalid {
        return Err(if run.is_none() {
            error::unknown("planned order", id)
        } else {
            error::stale_planned_order(id)
        });
    }
    let new = sqlx::query_as::<_, FirmPlannedOrder>(
        "INSERT INTO mrp_firm_planned_order (
             id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
             item_source_id, order_type, intercompany, vendor_id, src_site_location_id,
             bom_id, bom_revision_id, quantity, start_qty, release_date, receipt_date, available_date,
             mrp_start_date, mrp_due_date,origin_snapshot_at,origin_split_index,origin_admission_seq,first_need_date,refill_date)
         SELECT uuidv7(), mrp_run_id, id, item_id, site_location_id, demand_pool_id,
                item_source_id, order_type, intercompany, vendor_id, src_site_location_id,
                bom_id, bom_revision_id, quantity, start_qty, release_date, receipt_date, available_date,
                coalesce(mrp_start_date,release_date), coalesce(mrp_due_date,available_date),
                (SELECT snapshot_at FROM mrp_run WHERE id=$2),split_index,
                (SELECT admission_seq FROM mrp_run WHERE id=$2),
                (SELECT min(r.need_date) FROM mrp_supply s
                 JOIN mrp_pegging g ON g.mrp_run_id=s.mrp_run_id AND g.supply_id=s.id
                 JOIN mrp_requirement r ON r.mrp_run_id=g.mrp_run_id AND r.id=g.requirement_id
                 WHERE s.mrp_run_id=$2 AND s.planned_order_id=p.id),
                CASE WHEN trigger_type='safety_stock_refill' THEN (
                    SELECT min(m.suggested_date) FROM mrp_supply s JOIN mrp_action_message m
                    ON m.mrp_run_id=s.mrp_run_id AND m.supply_id=s.id
                    WHERE s.mrp_run_id=$2 AND s.planned_order_id=p.id AND m.action_type='capacity_delay') END
         FROM mrp_planned_order p WHERE id = ANY($1) AND mrp_run_id = $2 ORDER BY id
         ON CONFLICT (origin_planned_order_id) DO NOTHING
         RETURNING *, true AS created",
    )
    .bind(&ids)
    .bind(authority)
    .fetch_all(&mut *db)
    .await?;
    let fresh: Vec<_> = new
        .iter()
        .filter(|o| o.order_type != "purchase")
        .map(|o| o.id)
        .collect();
    if !fresh.is_empty() {
        sqlx::query(
            "INSERT INTO mrp_firm_operation
            (firm_planned_order_id,bom_operation_id,position,operation_yield_pct,input_pct)
            SELECT f.id,o.bom_operation_id,o.position,o.operation_yield_pct,o.input_pct
            FROM mrp_firm_planned_order f JOIN mrp_run_operation o
              ON o.mrp_run_id=f.origin_run_id AND o.bom_revision_id=f.bom_revision_id
            WHERE f.id=ANY($1)",
        )
        .bind(&fresh)
        .execute(&mut *db)
        .await?;
        freeze_lines(db, &fresh).await?;
        // Re-firming reuses the original rows. Older plans can have overlapping
        // estimates for past-due lots, which do not reserve capacity.
        sqlx::query(
            "INSERT INTO mrp_firm_planned_order_load
                 (firm_planned_order_id, bom_operation_id, work_center_id, load_date, load_s)
             SELECT f.id, l.bom_operation_id, l.work_center_id, l.load_date, l.load_s
             FROM mrp_firm_planned_order f
             JOIN mrp_planned_order p ON p.mrp_run_id=f.origin_run_id AND p.id=f.origin_planned_order_id
             JOIN mrp_planned_order_load l ON l.mrp_run_id=p.mrp_run_id AND l.planned_order_id=p.id
             WHERE f.id=ANY($1) AND NOT p.past_due",
        )
        .bind(&fresh)
        .execute(&mut *db)
        .await?;
    }
    let mut changed = new;
    if changed.len() < ids.len() {
        changed.extend(
            sqlx::query_as::<_, FirmPlannedOrder>(
                "UPDATE mrp_firm_planned_order SET status='firmed'
             WHERE origin_planned_order_id=ANY($1) AND status='cancelled'
             RETURNING *, true AS created",
            )
            .bind(&ids)
            .fetch_all(&mut *db)
            .await?,
        );
    }
    let firm_ids: Vec<_> = changed.iter().map(|o| o.id).collect();
    whole_units::check_firm_orders(db, &firm_ids).await?;
    control::advance_firming_seq(db).await?;
    orders.extend(changed);
    Ok(orders)
}

async fn freeze_lines(db: &mut PgConnection, ids: &[Uuid]) -> Result<(), Error> {
    // Ordinary lines have no saved rate. Keep a live rate only if it
    // still explains the planned quantity.
    let candidates: Vec<(Uuid, Decimal, Decimal, Decimal, bool, Decimal)> = sqlx::query_as(
        "SELECT r.id,o.start_qty,b.quantity_per_unit*u.conversion_rate,
                coalesce(o.parent_stock_rate,1),y.whole_units,r.required_qty
         FROM mrp_firm_planned_order f
         JOIN mrp_planned_order o ON o.mrp_run_id=f.origin_run_id AND o.id=f.origin_planned_order_id
         JOIN mrp_requirement r ON r.mrp_run_id=o.mrp_run_id AND r.demand_planned_order_id=o.id
         JOIN bom_operation_line b ON b.id=r.bom_operation_line_id AND b.item_id=r.item_id
         JOIN unit_of_measure u ON u.id=b.uom_id
         JOIN item i ON i.id=r.item_id JOIN unit_of_measure_type y ON y.id=i.uom_type_id
         WHERE f.id=ANY($1) AND o.order_type='work' AND r.parent_requirement_id IS NULL
           AND NOT EXISTS (SELECT FROM mrp_run_component c WHERE c.mrp_run_id=r.mrp_run_id
                           AND c.bom_operation_line_id=b.id)",
    )
    .bind(ids)
    .fetch_all(&mut *db)
    .await?;
    let mut matching = Vec::new();
    for (id, start, n, d, whole, planned) in candidates {
        if mrp_core::qty::part_need(start, n, d, Decimal::ONE, whole).ok() == Some(planned) {
            matching.push(id);
        }
    }
    // Phantom expansion preserves the enabled lot at every depth. Exclude
    // intermediaries using only that lot's lineage, even if the BOM has changed.
    // An empty expansion has no children, no pegs and zero uncovered_qty.
    // A real leaf has a peg in this run or a positive uncovered_qty.
    sqlx::query(
        "WITH RECURSIVE inputs AS (
             SELECT r.*, o.order_type, f.id AS firm_id,coalesce(o.parent_stock_rate,1) AS parent_rate,
                    coalesce(c.consuming_operation_id,b.bom_operation_id) AS operation_id,
                    coalesce(c.quantity_per_unit*c.conversion_rate,CASE WHEN r.id=ANY($2) THEN b.quantity_per_unit*u.conversion_rate END) AS rate,
                    coalesce(c.component_yield_pct,100) AS pct,coalesce(c.variable_consumption,false) AS variable,
                    c.component_stock_rate AS stock
             FROM mrp_requirement r
             LEFT JOIN mrp_run_component c ON c.mrp_run_id=r.mrp_run_id AND c.bom_operation_line_id=r.bom_operation_line_id
             LEFT JOIN bom_operation_line b ON b.id=r.bom_operation_line_id AND b.item_id=r.item_id
             LEFT JOIN unit_of_measure u ON u.id=b.uom_id
             JOIN mrp_supply s ON s.mrp_run_id = r.mrp_run_id AND s.id = r.enables_supply_id
             JOIN mrp_planned_order o ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_planned_order_id
             JOIN mrp_firm_planned_order f ON f.origin_run_id=s.mrp_run_id AND f.origin_planned_order_id=s.planned_order_id
             WHERE f.id=ANY($1)
         ), owners AS (
             SELECT i.firm_id,i.id,i.operation_id AS bom_operation_id,
                    i.rate AS numerator,i.parent_rate AS denominator,i.stock,i.pct
             FROM inputs i WHERE i.parent_requirement_id IS NULL
             UNION ALL
             SELECT i.firm_id,i.id,o.bom_operation_id,o.numerator*i.rate,
                    o.denominator*o.stock*o.pct*0.01,i.stock,i.pct
             FROM owners o JOIN inputs i ON i.parent_requirement_id=o.id AND i.firm_id=o.firm_id
         ), leaves AS (
         SELECT uuidv7() AS line_id, r.firm_id, row_number() OVER (PARTITION BY r.firm_id ORDER BY r.id),
                CASE r.order_type
                    WHEN 'work' THEN 'component'
                    WHEN 'transfer' THEN 'transfer_dispatch'
                END AS case_type,
                r.item_id, r.site_location_id, r.demand_pool_id, r.bom_operation_line_id,
                r.required_qty, r.need_date, owner.bom_operation_id AS consumer,r.pct,r.variable,r.parent_requirement_id IS NOT NULL AS phantom,
                owner.numerator,owner.denominator
         FROM inputs r LEFT JOIN owners owner ON owner.id=r.id AND owner.firm_id=r.firm_id
         WHERE NOT EXISTS (SELECT 1 FROM inputs child WHERE child.firm_id = r.firm_id AND child.parent_requirement_id = r.id)
           AND (r.uncovered_qty > 0 OR EXISTS (
               SELECT 1 FROM mrp_pegging p
               WHERE p.mrp_run_id = r.mrp_run_id AND p.requirement_id = r.id
           ))
         )
         INSERT INTO mrp_firm_planned_order_line (
             id, firm_planned_order_id, line_number, line_type, item_id, site_location_id,
             demand_pool_id, bom_operation_line_id, quantity, need_date, consuming_operation_id,from_phantom,component_yield_pct,variable_consumption,ratio_numerator,ratio_denominator)
         SELECT line_id,firm_id,row_number,case_type,item_id,site_location_id,demand_pool_id,
                bom_operation_line_id,required_qty,need_date,consumer,phantom,pct,variable,
                CASE WHEN denominator>0 THEN numerator END,
                CASE WHEN numerator IS NOT NULL AND denominator>0 THEN denominator END FROM leaves",
    )
    .bind(ids)
    .bind(matching)
    .execute(db)
    .await?;
    Ok(())
}
