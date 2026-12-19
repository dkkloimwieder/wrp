//! Open work orders and their remaining material inputs (section 4.2, item 3).
//!
//! Use the job's own lines, including manual edits. An input is needed at
//! operation start, falling back to job start and finally the planning date.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{
    Calendar, DemandOccurrence, DemandRef, EnabledSupply, PlanningSnapshot, PoolNodeKey,
    SupplyKind, SupplyOccurrence, schedule,
};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::key;
use crate::{Error, base_quantity, error};

#[derive(sqlx::FromRow)]
struct Input {
    id: Uuid,
    work_order_id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    bom_operation_line_id: Option<Uuid>,
    need_date: NaiveDate,
    quantity: Option<Decimal>,
}

#[derive(sqlx::FromRow)]
struct Output {
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    remaining: Decimal,
    conversion_rate: Option<Decimal>,
    planned_start: Option<NaiveDate>,
    planned_end: Option<NaiveDate>,
    required_completion: Option<NaiveDate>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    timezone: &str,
    snapshot: &mut PlanningSnapshot,
) -> Result<(), Error> {
    let jobs_with_inputs = load_inputs(db, timezone, snapshot).await?;
    let rows = sqlx::query_as::<_, Output>(
        "SELECT w.id, w.item_id, w.site_location_id, w.demand_pool_id,
                greatest(0, w.quantity - w.built_quantity) AS remaining, u.conversion_rate,
                (w.planned_start_at AT TIME ZONE $1::text)::date AS planned_start,
                (w.planned_end_at AT TIME ZONE $1::text)::date AS planned_end,
                (w.required_completion_at AT TIME ZONE $1::text)::date AS required_completion
         FROM work_order w
         JOIN work_order_status s ON s.id = w.status_id
         JOIN item i ON i.id = w.item_id
         LEFT JOIN unit_of_measure u ON u.id = w.uom_id AND u.uom_type_id = i.uom_type_id
         WHERE s.open ORDER BY w.id",
    )
    .bind(timezone)
    .fetch_all(db)
    .await?;

    if rows.is_empty() {
        return Ok(());
    }
    let calendars = schedule::CalendarIndex::new(snapshot).map_err(error::receipt_schedule)?;
    let processing: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .map(|p| ((&p.item_id, &p.site_location_id), p.gr_processing_days))
        .collect();
    let mut supplies = Vec::new();
    for row in rows {
        // Core requires each input to name an existing supply. A job with
        // no output left can still have material to consume.
        if row.remaining.is_zero() && !jobs_with_inputs.contains(&row.id) {
            continue;
        }
        let node = PoolNodeKey {
            item_id: key(row.item_id),
            site_location_id: key(row.site_location_id),
            demand_pool_id: key(row.demand_pool_id),
        };
        let calendar = calendars
            .site(&node.site_location_id)
            .map_err(error::receipt_schedule)?;
        let gr_processing_days = processing
            .get(&(&node.item_id, &node.site_location_id))
            .copied()
            .unwrap_or(0);
        let fixed_receipt_date = row.planned_end.or(row.required_completion);
        let available_date = fixed_receipt_date
            .map(|date| schedule::add_gr_days(&calendar, date, gr_processing_days))
            .transpose()
            .map_err(error::receipt_schedule)?;
        let remaining_run_days = row
            .planned_start
            .zip(row.planned_end)
            .map(|(start, end)| working_days(&calendar, start.max(snapshot.as_of_date), end))
            .transpose()?;
        supplies.push(SupplyOccurrence {
            kind: SupplyKind::WorkOrder,
            id: key(row.id),
            node,
            remaining_qty: base_quantity(
                row.remaining,
                row.conversion_rate.ok_or_else(error::wrong_uom)?,
            )?,
            fixed_receipt_date,
            revised_eta: None,
            available_date,
            start_date: row.planned_start,
            remaining_run_days,
            gr_processing_days,
            commitment_order_type: None,
            src_site_location_id: None,
        });
    }
    snapshot.supplies.extend(supplies);
    Ok(())
}

// Propagation starts on the first working day and adds the run duration
// strictly after that day. Count from the same starting point here.
fn working_days(calendar: &Calendar<'_>, start: NaiveDate, end: NaiveDate) -> Result<u32, Error> {
    let start = calendar
        .next_working_day(start)
        .map_err(error::receipt_schedule)?;
    let days = std::iter::successors(start.succ_opt(), NaiveDate::succ_opt)
        .take_while(|date| *date <= end)
        .filter(|date| calendar.is_working_day(*date))
        .count();
    u32::try_from(days).map_err(|_| error::horizon())
}

async fn load_inputs(
    db: &mut PgConnection,
    timezone: &str,
    snapshot: &mut PlanningSnapshot,
) -> Result<BTreeSet<Uuid>, Error> {
    // The catalog stores expected_quantity as an absolute amount and
    // scrap as a separate markup. Treat the unconsumed balance as net,
    // apply the allowance once and round only the final base-unit demand.
    let rows = sqlx::query_as::<_, Input>(
        "WITH inputs AS (
             SELECT l.id, o.work_order_id, l.item_id, w.site_location_id,
                    l.demand_pool_id, l.bom_operation_line_id,
                    coalesce((coalesce(o.planned_start_at, w.planned_start_at)
                              AT TIME ZONE $1::text)::date, $2::date) AS need_date,
                    round((l.expected_quantity - l.consumed_quantity) * u.conversion_rate
                          * (1 + l.scrap_allowance_rate), 6) AS quantity
             FROM work_order w
             JOIN work_order_status ws ON ws.id = w.status_id
             JOIN work_order_operation o ON o.work_order_id = w.id
             JOIN work_order_operation_status os ON os.id = o.status_id
             JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
             JOIN work_order_operation_line_status ls ON ls.id = l.status_id
             JOIN work_order_operation_line_type t ON t.id = l.type_id
             JOIN item i ON i.id = l.item_id
             LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
             WHERE ws.open AND os.open AND ls.open AND t.code = 'input'
               AND l.expected_quantity > l.consumed_quantity
         )
         SELECT * FROM inputs WHERE need_date <= $3 ORDER BY id",
    )
    .bind(timezone)
    .bind(snapshot.as_of_date)
    .bind(snapshot.calc_horizon_date)
    .fetch_all(db)
    .await?;

    let mut jobs_with_inputs = BTreeSet::new();
    for row in rows {
        let quantity = row.quantity.ok_or_else(error::wrong_uom)?;
        if quantity.is_zero() {
            return Err(error::quantity());
        }
        jobs_with_inputs.insert(row.work_order_id);
        snapshot.demands.push(DemandOccurrence {
            demand: DemandRef::WorkOrderOperationLine(key(row.id)),
            node: PoolNodeKey {
                item_id: key(row.item_id),
                site_location_id: key(row.site_location_id),
                demand_pool_id: key(row.demand_pool_id),
            },
            need_date: row.need_date,
            quantity,
            priority: 0,
            enables_supply: Some(EnabledSupply::WorkOrder(key(row.work_order_id))),
            parent: None,
            bom_operation_line_id: row.bom_operation_line_id.map(key),
        });
    }
    Ok(jobs_with_inputs)
}
