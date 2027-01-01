//! Convert a firm planned order to one operational order (section 4.5).
//!
//! The repository lock order is planning control first, then the firm planned order,
//! even though section 4.5 names the firm planned order first.
//!
//! Stand-in defaults
//!
//! - Purchase and work orders use the receiving site's subsidiary. Transfers
//!   identify both sites and have no separate intercompany flag.
//! - Standard orders and operations start open. Numbers use the firm planned order
//!   UUID with a type prefix and child line numbers. Issue dates use release.
//! - Dates become local midnight in the planning timezone. Purchase lines
//!   request the [due date](mrp_core::schedule::due_date) and promise the receipt
//!   date. Both are before goods processing. The next run adds the present processing
//!   days to the request, so conversion subtracts the same days. The purchase then
//!   still covers its first need. Work orders are due at the due date of the plan.
//!   Transfers have only one date.
//! - Each item uses its family's active base unit. Frozen component
//!   quantities include loss. A direct line keeps the quantity before loss and its yield.
//!   Only exact ratios fit in six places. A phantom leaf keeps its gross quantity.
//! - Copy the selected revision's active operations, including optional ones.
//!   Inputs without a source in that route go under the first operation
//!   with no source reference. Operations without inputs start at release.

use chrono::NaiveDate;
use mrp_core::{Calendar, CalendarDef, OrderType, schedule};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{Error, error, extract::key};

/// A change in nominal availability at the receiving site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvailabilityChange {
    /// Availability frozen when the planner firmed the planned order.
    pub frozen_date: NaiveDate,
    /// Availability of the same physical receipt under the current policy and calendar.
    pub operational_date: NaiveDate,
}

/// A frozen input without a direct BOM line on the route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FallbackAssignment {
    /// Identifier of the frozen firm planned order line.
    pub firm_planned_order_line_id: Uuid,
    /// Frozen line number preserved on the work order input.
    pub line_number: i32,
    /// Number of the work order operation that received the input.
    pub operation_number: i32,
}

/// The operational order associated with a firm planned order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertedOrder {
    /// Type of operational document.
    pub order_type: OrderType,
    /// Order header identifier.
    pub order_id: Uuid,
    /// True only for the call that created the order.
    pub created: bool,
    /// Change in availability at creation. Absent for unchanged dates and retries.
    pub availability_change: Option<AvailabilityChange>,
    /// Unmatched inputs assigned by this call, in frozen line order. Empty on retries.
    pub fallback_assignments: Vec<FallbackAssignment>,
}

/// Converts a firm planned order once, returning the same order on retries.
///
/// Only the creating call reports availability changes and fallback assignments.
/// Retries return the stored order ID without reading current policies or inputs.
///
/// # Errors
///
/// Rejects unknown or cancelled firm planned orders. A new conversion also requires
/// a valid timezone, receiving calendar, base units and operational catalog references.
pub async fn convert_firm_planned_order(
    pool: &PgPool,
    firm_planned_order_id: Uuid,
) -> Result<ConvertedOrder, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    crate::control::lock_planning_control(&mut tx).await?;
    let (order_type, status, converted): (String, String, Option<Uuid>) = sqlx::query_as(
        "SELECT order_type, status,
                coalesce(converted_purchase_order_id, converted_work_order_id, converted_transfer_order_id)
         FROM mrp_firm_planned_order
         WHERE id = $1 FOR UPDATE",
    )
    .bind(firm_planned_order_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| error::unknown("firm planned order", firm_planned_order_id))?;
    let order_type = match order_type.as_str() {
        "purchase" => OrderType::Purchase,
        "work" => OrderType::Work,
        "transfer" => OrderType::Transfer,
        _ => return Err(error::unknown("type of firm planned order", order_type)),
    };
    // The database requires an order ID exactly when the status is converted.
    if let Some(order_id) = converted {
        tx.commit().await?;
        return Ok(ConvertedOrder {
            order_type,
            order_id,
            created: false,
            availability_change: None,
            fallback_assignments: Vec::new(),
        });
    }
    if status == "cancelled" {
        return Err(error::cancelled_firm_planned_order(firm_planned_order_id));
    }

    let timezone: String =
        sqlx::query_scalar("SELECT timezone FROM system_setting WHERE singleton_key")
            .fetch_one(&mut *tx)
            .await?;
    // Transaction-local so that date casts cannot affect the next pool user.
    sqlx::query("SELECT set_config('TimeZone', $1, true)")
        .bind(&timezone)
        .fetch_one(&mut *tx)
        .await
        .map_err(
            |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
                Some("22023") => error::timezone(&timezone),
                _ => Error::from(e),
            },
        )?;
    let ReceiptDetails {
        uom,
        due_date,
        requested_date,
        availability_change,
    } = receipt_details(&mut tx, firm_planned_order_id).await?;
    let (order_id, fallback_assignments) = match order_type {
        OrderType::Purchase => (
            purchase(&mut tx, firm_planned_order_id, uom, requested_date).await?,
            Vec::new(),
        ),
        OrderType::Work => work(&mut tx, firm_planned_order_id, uom, due_date).await?,
        OrderType::Transfer => (
            transfer(&mut tx, firm_planned_order_id, uom).await?,
            Vec::new(),
        ),
    };
    sqlx::query(
        "UPDATE mrp_firm_planned_order SET status = 'converted',
                converted_purchase_order_id = CASE WHEN order_type = 'purchase' THEN $2::uuid END,
                converted_work_order_id = CASE WHEN order_type = 'work' THEN $2 END,
                converted_transfer_order_id = CASE WHEN order_type = 'transfer' THEN $2 END
         WHERE id = $1 AND status = 'firmed' RETURNING id",
    )
    .bind(firm_planned_order_id)
    .bind(order_id)
    .fetch_one(&mut *tx)
    .await?;
    crate::control::advance_firming_seq(&mut tx).await?;
    tx.commit().await?;
    Ok(ConvertedOrder {
        order_type,
        order_id,
        created: true,
        availability_change,
        fallback_assignments,
    })
}

struct ReceiptDetails {
    uom: Uuid,
    /// Date on which a work order must be complete.
    due_date: NaiveDate,
    /// The due date with the present processing days, for a purchase line.
    requested_date: NaiveDate,
    availability_change: Option<AvailabilityChange>,
}

// All three order types carry the physical receipt date. Use the same
// destination processing rule as extraction, including zero days without a policy.
async fn receipt_details(db: &mut PgConnection, id: Uuid) -> Result<ReceiptDetails, Error> {
    #[derive(sqlx::FromRow)]
    struct Receipt {
        uom_id: Uuid,
        site_location_id: Uuid,
        receipt_date: NaiveDate,
        available_date: NaiveDate,
        /// Earliest need with a peg to the planned order, from its run or from the firm order.
        first_need: Option<NaiveDate>,
        gr_processing_days: i32,
        calendar_id: Option<Uuid>,
        workday_mask: Option<i16>,
        exceptions: Vec<(NaiveDate, bool)>,
    }
    let row: Receipt = sqlx::query_as(
        "SELECT u.id AS uom_id, c.site_location_id, c.receipt_date, c.available_date,
                coalesce((SELECT min(r.need_date) FROM mrp_supply s
                 JOIN mrp_pegging g ON g.mrp_run_id = s.mrp_run_id AND g.supply_id = s.id
                 JOIN mrp_requirement r ON r.mrp_run_id = g.mrp_run_id AND r.id = g.requirement_id
                 WHERE s.mrp_run_id = c.origin_run_id
                   AND s.planned_order_id = c.origin_planned_order_id),
                         c.mrp_due_date) AS first_need,
                coalesce(p.gr_processing_days, 0) AS gr_processing_days,
                cal.id AS calendar_id, cal.workday_mask,
                ARRAY(SELECT (e.exception_date, e.working_day) FROM calendar_exception e
                      WHERE e.calendar_id = cal.id) AS exceptions
         FROM mrp_firm_planned_order c JOIN item i ON i.id = c.item_id
         JOIN unit_of_measure u ON u.uom_type_id = i.uom_type_id AND u.base AND u.active
         LEFT JOIN item_planning_policy p ON p.item_id = c.item_id AND p.site_location_id = c.site_location_id
         LEFT JOIN location_calendar lc ON lc.site_location_id = c.site_location_id
         LEFT JOIN calendar cal ON cal.id = lc.calendar_id AND cal.active
         WHERE c.id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or_else(error::wrong_uom)?;
    let Some((calendar_id, mask)) = row.calendar_id.zip(row.workday_mask) else {
        return Err(error::missing_calendar(row.site_location_id));
    };
    let calendar = CalendarDef {
        id: key(calendar_id),
        workday_mask: u8::try_from(mask).map_err(|_| error::unknown("workday mask", mask))?,
        exceptions: row.exceptions.into_iter().collect(),
    };
    let days = u32::try_from(row.gr_processing_days)
        .map_err(|_| error::unknown("gr_processing_days", row.gr_processing_days))?;
    let calendar = Calendar::new(&calendar);
    let operational_date = schedule::add_gr_days(&calendar, row.receipt_date, days)
        .map_err(error::receipt_schedule)?;
    let frozen_date = row.available_date;
    let due_date =
        schedule::stored_due_date(&calendar, row.receipt_date, frozen_date, row.first_need)
            .map_err(error::receipt_schedule)?;
    let requested_date = schedule::due_date(&calendar, row.receipt_date, row.first_need, days)
        .map_err(error::receipt_schedule)?;
    let availability_change = (operational_date != frozen_date).then_some(AvailabilityChange {
        frozen_date,
        operational_date,
    });
    Ok(ReceiptDetails {
        uom: row.uom_id,
        due_date,
        requested_date,
        availability_change,
    })
}

async fn purchase(
    db: &mut PgConnection,
    id: Uuid,
    uom: Uuid,
    requested_date: NaiveDate,
) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(concat!(
        "WITH header AS (
             INSERT INTO purchase_order
                 (number, subsidiary_id, site_location_id, vendor_id, issued_at, type_id, status_id)
             SELECT 'PO-' || c.id, s.subsidiary_id, s.id, c.vendor_id, ",
        crate::day_start_sql!("c.release_date", "current_setting('TimeZone')"),
        ",
                    (SELECT id FROM purchase_order_type WHERE code = 'standard'),
                    (SELECT id FROM purchase_order_status WHERE code = 'open')
             FROM mrp_firm_planned_order c JOIN location s ON s.id = c.site_location_id
             WHERE c.id = $1 RETURNING id, number
         )
         INSERT INTO purchase_order_line
             (purchase_order_id, line_number, number, item_id, demand_pool_id, uom_id,
              ordered_quantity, requested_at, promised_at, status_id)
         SELECT h.id, 1, h.number || '-1', c.item_id, c.demand_pool_id, $2,
                c.quantity, ",
        crate::day_start_sql!("$3::date", "current_setting('TimeZone')"),
        ", ",
        crate::day_start_sql!("c.receipt_date", "current_setting('TimeZone')"),
        ",
                (SELECT id FROM purchase_order_line_status WHERE code = 'open')
         FROM header h CROSS JOIN mrp_firm_planned_order c WHERE c.id = $1
         RETURNING purchase_order_id"
    ))
    .bind(id)
    .bind(uom)
    .bind(requested_date)
    .fetch_one(db)
    .await
}

async fn transfer(db: &mut PgConnection, id: Uuid, uom: Uuid) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(concat!(
        "WITH header AS (
             INSERT INTO transfer_order
                 (number, src_site_location_id, dst_site_location_id, dispatch_at, delivery_at,
                  issued_at, type_id, status_id)
             SELECT 'TO-' || id, src_site_location_id, site_location_id, ",
        crate::day_start_sql!("release_date", "current_setting('TimeZone')"),
        ", ",
        crate::day_start_sql!("receipt_date", "current_setting('TimeZone')"),
        ",
                    ",
        crate::day_start_sql!("release_date", "current_setting('TimeZone')"),
        ", (SELECT id FROM transfer_order_type WHERE code = 'standard'),
                    (SELECT id FROM transfer_order_status WHERE code = 'open')
             FROM mrp_firm_planned_order WHERE id = $1 RETURNING id, number
         )
         INSERT INTO transfer_order_line
             (transfer_order_id, line_number, number, item_id, demand_pool_id, uom_id,
              quantity, status_id)
         SELECT h.id, 1, h.number || '-1', c.item_id, c.demand_pool_id, $2, c.quantity,
                (SELECT id FROM transfer_order_line_status WHERE code = 'open')
         FROM header h CROSS JOIN mrp_firm_planned_order c WHERE c.id = $1
         RETURNING transfer_order_id"
    ))
    .bind(id)
    .bind(uom)
    .fetch_one(db)
    .await
}

async fn work(
    db: &mut PgConnection,
    id: Uuid,
    uom: Uuid,
    due_date: NaiveDate,
) -> Result<(Uuid, Vec<FallbackAssignment>), Error> {
    // The header FK permits historical orders to retain a deactivated association.
    // New generation needs approval to remain active through commit.
    sqlx::query(
        "SELECT b.active FROM bom_site b JOIN mrp_firm_planned_order c
           ON c.bom_id = b.bom_id AND c.site_location_id = b.site_location_id
         WHERE c.id = $1 AND b.active FOR UPDATE OF b",
    )
    .bind(id)
    .fetch_optional(&mut *db)
    .await?
    .ok_or_else(|| error::inactive_bom_site(id))?;

    let job: Uuid = sqlx::query_scalar(concat!(
        "INSERT INTO work_order
             (number, subsidiary_id, site_location_id, item_id, demand_pool_id, uom_id,
              bom_id, bom_revision_id, quantity, start_qty, planned_start_at, planned_end_at,
              required_completion_at, issued_at, type_id, status_id)
         SELECT 'WO-' || c.id, s.subsidiary_id, s.id, c.item_id, c.demand_pool_id, $2,
                c.bom_id, c.bom_revision_id, c.quantity, c.start_qty, ",
        crate::day_start_sql!("c.release_date", "current_setting('TimeZone')"),
        ", ",
        crate::day_start_sql!("c.receipt_date", "current_setting('TimeZone')"),
        ",
                ",
        crate::day_start_sql!("$3::date", "current_setting('TimeZone')"),
        ", ",
        crate::day_start_sql!("c.release_date", "current_setting('TimeZone')"),
        ",
                (SELECT id FROM work_order_type WHERE code = 'standard'),
                (SELECT id FROM work_order_status WHERE code = 'open')
         FROM mrp_firm_planned_order c JOIN location s ON s.id = c.site_location_id
         WHERE c.id = $1 RETURNING id"
    ))
    .bind(id)
    .bind(uom)
    .bind(due_date)
    .fetch_one(&mut *db)
    .await?;

    let assignments = copy_operations(db, id, job).await?;
    Ok((job, assignments))
}

async fn copy_operations(
    db: &mut PgConnection,
    id: Uuid,
    job: Uuid,
) -> Result<Vec<FallbackAssignment>, Error> {
    // Resolve lineage once for both operation dates and input ownership. Only
    // the route comes from the BOM. Section 4.1 gives all inputs of a lot the
    // same need date, which extraction reads from their operation's start.
    type CopyResult = (bool, bool, bool, Vec<(Uuid, i32, i32)>);
    let (has_operations, missing_unit, changed_route, assignments): CopyResult = sqlx::query_as(concat!(
        "WITH route AS (
             SELECT o.*, coalesce((f.route_yields->'steps'->>(row_number() OVER (ORDER BY o.line_number)::int - 1))::numeric,100) AS saved_pct
             FROM bom_operation o JOIN mrp_firm_planned_order f ON f.id=$1
             JOIN bom_operation_status s ON s.id = o.status_id
             JOIN work_order w ON w.bom_revision_id = o.bom_revision_id
             WHERE w.id = $2 AND s.code = 'active'
         ), inputs AS (
             SELECT l.*, b.id AS source_line_id, f.route_yields->b.id::text AS settings,
                    (f.route_yields->>'stock')::numeric AS saved_stock,
                    (f.route_yields->l.id::text->>'numerator')::numeric AS numerator,
                    (f.route_yields->l.id::text->>'denominator')::numeric AS denominator,
                    coalesce((SELECT id FROM route WHERE id=coalesce(l.consuming_operation_id,
                             (f.route_yields->b.id::text->>'operation')::uuid)),b.bom_operation_id,
                             (SELECT id FROM route ORDER BY line_number LIMIT 1)) AS operation_id
             FROM mrp_firm_planned_order_line l JOIN mrp_firm_planned_order f ON f.id=l.firm_planned_order_id
             LEFT JOIN (bom_operation_line b JOIN route r ON r.id = b.bom_operation_id)
               ON b.id = l.bom_operation_line_id
             WHERE l.firm_planned_order_id = $1 AND l.line_type = 'component'
         ), ratios AS (
             SELECT l.id, need.parts AS numerator, coalesce(l.saved_stock,stock.conversion_rate) AS denominator,
                    CASE WHEN ratio.per_unit * coalesce(l.saved_stock,stock.conversion_rate) = need.parts THEN ratio.per_unit END AS per_unit,
                    part_balance(need.parts * w.start_qty, coalesce(l.saved_stock,stock.conversion_rate), y.whole_units) AS expected
             FROM inputs l JOIN bom_operation_line b ON b.id = l.source_line_id AND (b.item_id = l.item_id OR l.settings IS NOT NULL)
             JOIN unit_of_measure u ON u.id = b.uom_id
             JOIN item part ON part.id = l.item_id
             JOIN unit_of_measure_type y ON y.id = part.uom_type_id
             JOIN work_order w ON w.id = $2 JOIN item made ON made.id = w.item_id
             JOIN unit_of_measure stock ON stock.id = made.stock_uom_id
             CROSS JOIN LATERAL (
                 SELECT coalesce((l.settings->>'rate')::numeric * (l.settings->>'conversion')::numeric,b.quantity_per_unit * u.conversion_rate) AS parts
             ) need
             CROSS JOIN LATERAL (
                 SELECT round(need.parts / coalesce(l.saved_stock,stock.conversion_rate), 6) AS per_unit
             ) ratio
             WHERE l.settings IS NOT NULL OR
                 part_balance(need.parts * w.start_qty,coalesce(l.saved_stock,stock.conversion_rate),y.whole_units) = l.quantity
             UNION ALL
             SELECT l.id, l.numerator,l.denominator,NULL,
                    part_balance(l.numerator * w.start_qty,l.denominator,y.whole_units)
             FROM inputs l JOIN route r ON r.id=l.operation_id
             JOIN work_order w ON w.id=$2 JOIN item i ON i.id=l.item_id
             JOIN unit_of_measure_type y ON y.id=i.uom_type_id
             WHERE l.source_line_id IS NULL AND l.denominator > 0
         ), operations AS (
             INSERT INTO work_order_operation
                 (work_order_id, line_number, number, bom_operation_id, optional, operation_yield_pct,
                  work_center_id, location_id, setup_time, run_rate, quantity, uom_id,
                  planned_start_at, planned_end_at, type_id, status_id)
             SELECT w.id, r.line_number, w.number || '-' || r.line_number, r.id, r.optional, r.saved_pct,
                    r.work_center_id, r.location_id, r.setup_time, r.run_rate, w.start_qty, w.uom_id,
                    coalesce((SELECT DISTINCT ", crate::day_start_sql!("need_date", "current_setting('TimeZone')"), " FROM inputs
                              WHERE operation_id = r.id), w.planned_start_at),
                    w.planned_end_at,
                    (SELECT id FROM work_order_operation_type WHERE code = 'standard'),
                    (SELECT id FROM work_order_operation_status WHERE code = 'open')
             FROM route r CROSS JOIN work_order w WHERE w.id = $2 ORDER BY r.line_number
             RETURNING id, number, line_number, bom_operation_id
         ), components AS (
             INSERT INTO work_order_operation_line
                 (work_order_operation_id, line_number, number, item_id, demand_pool_id, uom_id,
                  expected_quantity, quantity_per_unit, ratio_numerator, ratio_denominator, component_yield_pct, variable_consumption, bom_operation_line_id, type_id, status_id,
                  requirement_id)
             SELECT o.id, l.line_number, o.number || '-' || l.line_number,
                    l.item_id, l.demand_pool_id, u.id, coalesce(ratios.expected,l.quantity), ratios.per_unit, ratios.numerator, ratios.denominator,
                    coalesce((l.settings->>'pct')::numeric,100), coalesce((l.settings->>'variable')::boolean,false), l.source_line_id,
                    (SELECT id FROM work_order_operation_line_type WHERE code = 'input'),
                    (SELECT id FROM work_order_operation_line_status WHERE code = 'open'),
                    (SELECT id FROM operation_requirement WHERE code = 'material')
             FROM inputs l JOIN operations o ON o.bom_operation_id = l.operation_id
             JOIN item i ON i.id = l.item_id
             LEFT JOIN ratios ON ratios.id = l.id
             LEFT JOIN unit_of_measure u ON u.uom_type_id = i.uom_type_id AND u.base AND u.active
             RETURNING uom_id
         )
         SELECT EXISTS (SELECT FROM operations),
                EXISTS (SELECT FROM components WHERE uom_id IS NULL),
                (SELECT coalesce(route_yields->'ids' <> to_jsonb(ARRAY(SELECT id FROM route ORDER BY line_number)),false)
                 FROM mrp_firm_planned_order WHERE id=$1),
                ARRAY(SELECT (l.id, l.line_number, o.line_number)
                      FROM inputs l JOIN operations o ON o.bom_operation_id = l.operation_id
                      WHERE l.source_line_id IS NULL ORDER BY l.line_number)"),
    )
    .bind(id)
    .bind(job)
    .fetch_one(db)
    .await?;
    if changed_route {
        return Err(error::invalid_result("BOM route changed after planning"));
    }
    if !has_operations {
        return Err(error::missing_bom_operation(id));
    }
    // The stand-in permits NULL input units. Roll back instead of losing a component.
    if missing_unit {
        return Err(error::wrong_uom());
    }
    Ok(assignments
        .into_iter()
        .map(
            |(firm_planned_order_line_id, line_number, operation_number)| FallbackAssignment {
                firm_planned_order_line_id,
                line_number,
                operation_number,
            },
        )
        .collect())
}
