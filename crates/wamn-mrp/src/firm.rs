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
    /// Snapshot instant of the originating run, absent if the run was removed.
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
    let existing: Option<FirmPlannedOrder> = sqlx::query_as(
        "SELECT c.*, r.snapshot_at AS origin_snapshot_at, false AS created
         FROM mrp_firm_planned_order c LEFT JOIN mrp_run r ON r.id = c.origin_run_id
         WHERE c.origin_planned_order_id = $1",
    )
    .bind(planned_order_id)
    .fetch_optional(&mut *tx)
    .await?;
    let cancelled = match existing {
        Some(order) if order.status == "cancelled" => Some(order.id),
        Some(order) => {
            tx.commit().await?;
            return Ok(order);
        }
        None => None,
    };

    let run_id: Uuid = sqlx::query_scalar("SELECT mrp_run_id FROM mrp_planned_order WHERE id = $1")
        .bind(planned_order_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| error::unknown("planned order", planned_order_id))?;
    if authority != Some(run_id) {
        return Err(error::stale_planned_order(planned_order_id));
    }

    let firm_planned_order = match cancelled {
        Some(id) => firm_again(&mut tx, id).await?,
        None => claim(&mut tx, planned_order_id, run_id).await?,
    };
    control::advance_firming_seq(&mut tx).await?;
    tx.commit().await?;
    Ok(firm_planned_order)
}

/// Sets a cancelled firm order back to firmed.
///
/// The rows of a published plan never change, so the frozen values are still those of
/// the planned order.
async fn firm_again(db: &mut PgConnection, id: Uuid) -> Result<FirmPlannedOrder, Error> {
    // A cancelled order does not count when an item gets whole units.
    whole_units::check_firm_order(db, id).await?;
    let order = sqlx::query_as(
        "UPDATE mrp_firm_planned_order SET status = 'firmed'
         WHERE id = $1 AND status = 'cancelled'
         RETURNING *, (SELECT snapshot_at FROM mrp_run r WHERE r.id = origin_run_id) AS origin_snapshot_at,
                   true AS created",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(order)
}

/// Copies a planned order with its inputs and hours to a new firm order.
async fn claim(
    db: &mut PgConnection,
    planned_order_id: Uuid,
    run_id: Uuid,
) -> Result<FirmPlannedOrder, Error> {
    let firm_planned_order = sqlx::query_as::<_, FirmPlannedOrder>(
        "INSERT INTO mrp_firm_planned_order (
             id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
             item_source_id, order_type, intercompany, vendor_id, src_site_location_id,
             bom_id, bom_revision_id, quantity, start_qty, release_date, receipt_date, available_date)
         SELECT uuidv7(), mrp_run_id, id, item_id, site_location_id, demand_pool_id,
                item_source_id, order_type, intercompany, vendor_id, src_site_location_id,
                bom_id, bom_revision_id, quantity, start_qty, release_date, receipt_date, available_date
         FROM mrp_planned_order WHERE id = $1 AND mrp_run_id = $2
         RETURNING *, (SELECT snapshot_at FROM mrp_run WHERE id = $2) AS origin_snapshot_at,
                   true AS created",
    )
    .bind(planned_order_id)
    .bind(run_id)
    .fetch_one(&mut *db)
    .await?;
    if firm_planned_order.order_type != "purchase" {
        freeze_lines(&mut *db, &firm_planned_order).await?;
    }
    whole_units::check_firm_order(&mut *db, firm_planned_order.id).await?;
    // A late lot has no hours, so the next run looks for free hours for the firm order.
    // A plan of an older version can have hours for a past due lot. They overlap the hours
    // of other lots, so leave them out.
    sqlx::query(
        "INSERT INTO mrp_firm_planned_order_load
             (firm_planned_order_id, bom_operation_id, work_center_id, load_date, load_s)
         SELECT $1, l.bom_operation_id, l.work_center_id, l.load_date, l.load_s
         FROM mrp_planned_order_load l
         JOIN mrp_planned_order p ON p.mrp_run_id = l.mrp_run_id AND p.id = l.planned_order_id
         WHERE l.mrp_run_id = $2 AND l.planned_order_id = $3 AND NOT p.past_due",
    )
    .bind(firm_planned_order.id)
    .bind(run_id)
    .bind(planned_order_id)
    .execute(db)
    .await?;
    Ok(firm_planned_order)
}

async fn freeze_lines(
    db: &mut PgConnection,
    firm_planned_order: &FirmPlannedOrder,
) -> Result<(), Error> {
    // Phantom expansion preserves the enabled lot at every depth. Exclude
    // intermediaries using only that lot's lineage, even if the BOM has changed.
    // An empty expansion has no children, no pegs and zero uncovered_qty.
    // A real leaf has a peg in this run or a positive uncovered_qty.
    sqlx::query(
        "WITH inputs AS (
             SELECT r.*, o.order_type FROM mrp_requirement r
             JOIN mrp_supply s ON s.mrp_run_id = r.mrp_run_id AND s.id = r.enables_supply_id
             JOIN mrp_planned_order o ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_planned_order_id
             WHERE r.mrp_run_id = $1 AND s.planned_order_id = $2
         )
         INSERT INTO mrp_firm_planned_order_line (
             id, firm_planned_order_id, line_number, line_type, item_id, site_location_id,
             demand_pool_id, bom_operation_line_id, quantity, need_date)
         SELECT uuidv7(), $3, row_number() OVER (ORDER BY r.id),
                CASE r.order_type
                    WHEN 'work' THEN 'component'
                    WHEN 'transfer' THEN 'transfer_dispatch'
                END,
                r.item_id, r.site_location_id, r.demand_pool_id, r.bom_operation_line_id,
                r.required_qty, r.need_date
         FROM inputs r
         WHERE NOT EXISTS (SELECT 1 FROM inputs child WHERE child.parent_requirement_id = r.id)
           AND (r.uncovered_qty > 0 OR EXISTS (
               SELECT 1 FROM mrp_pegging p
               WHERE p.mrp_run_id = r.mrp_run_id AND p.requirement_id = r.id
           ))",
    )
    .bind(firm_planned_order.origin_run_id)
    .bind(firm_planned_order.origin_planned_order_id)
    .bind(firm_planned_order.id)
    .execute(db)
    .await?;
    Ok(())
}
