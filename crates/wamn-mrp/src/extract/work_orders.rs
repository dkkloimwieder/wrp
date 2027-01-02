//! Open work orders and their remaining material inputs (section 4.2, item 3).
//!
//! Use the job's own lines, including manual edits. An input is needed at
//! operation start, falling back to job start and finally the planning date.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{
    CapacityInput, CapacityOperation, DemandOccurrence, DemandRef, EnabledSupply, ExistingOrder,
    ExtKey, PlanningSnapshot, PoolNodeKey, RemainingOperation, StoredOperation, SupplyOccurrence,
    SupplyType,
};
use rust_decimal::{Decimal, RoundingStrategy};
use sqlx::{FromRow, PgConnection, Row};
use uuid::Uuid;

use super::{ExtractOptions, Occurrences, before, duration, key, node, working_days};
use crate::{Error, base_quantity, error};

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Input {
    order_number: String,
    operation_number: i32,
    line_number: i32,
    id: Uuid,
    pub(super) work_order_id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    bom_operation_line_id: Option<Uuid>,
    uom_id: Option<Uuid>,
    pub(super) need_date: NaiveDate,
    #[sqlx(skip)]
    quantity: Option<Decimal>,
    referenced: bool,
}

#[derive(sqlx::FromRow)]
struct Output {
    mrp_start: Option<NaiveDate>,
    mrp_due: Option<NaiveDate>,
    number: String,
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    bom_id: Option<Uuid>,
    scrapped_quantity: Decimal,

    built_quantity: Decimal,
    quantity: Decimal,
    start_qty: Decimal,
    uom_id: Uuid,
    conversion_rate: Option<Decimal>,
    unstarted: bool,
    planned_start_date: Option<NaiveDate>,
    planned_end_date: Option<NaiveDate>,
    required_completion_date: Option<NaiveDate>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    timezone: &str,
    out: &mut Occurrences<'_>,
    scheduled: Option<(&BTreeSet<Uuid>, &BTreeSet<Uuid>)>,
    progress: &crate::progress::Progress,
) -> Result<Vec<Input>, Error> {
    let mut pending = Vec::new();
    let (scheduled, ejected) = scheduled.unzip();
    let jobs_with_inputs =
        load_inputs(db, timezone, out, &mut pending, scheduled, progress).await?;
    let rows = sqlx::query_as::<_, Output>(
        "SELECT coalesce(f.mrp_start_date, f.release_date) AS mrp_start,
                coalesce(f.mrp_due_date, f.available_date) AS mrp_due,
                w.id, w.number, w.item_id, w.site_location_id, w.demand_pool_id, w.uom_id, w.bom_id,
                w.scrapped_quantity, w.built_quantity,
                w.quantity, w.start_qty, u.conversion_rate,
                w.built_quantity = 0 AND w.scrapped_quantity = 0 AND NOT EXISTS (
                    SELECT 1 FROM work_order_operation o
                    JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
                    JOIN work_order_operation_line_type t ON t.id = l.type_id
                    WHERE o.work_order_id = w.id AND t.code = 'input' AND l.consumed_quantity > 0
                ) AS unstarted,
                CASE WHEN NOT (w.id = ANY($2)) OR isfinite(w.planned_start_at)
                     THEN (w.planned_start_at AT TIME ZONE $1::text)::date END AS planned_start_date,
                CASE WHEN NOT (w.id = ANY($2)) OR isfinite(w.planned_end_at)
                     THEN (w.planned_end_at AT TIME ZONE $1::text)::date END AS planned_end_date,
                CASE WHEN NOT (w.id = ANY($2)) OR isfinite(w.required_completion_at)
                     THEN (w.required_completion_at AT TIME ZONE $1::text)::date END AS required_completion_date
         FROM work_order w
         LEFT JOIN mrp_firm_planned_order f ON f.converted_work_order_id=w.id AND f.item_id=w.item_id
         JOIN work_order_status s ON s.id = w.status_id
         JOIN item i ON i.id = w.item_id
         LEFT JOIN unit_of_measure u ON u.id = w.uom_id AND u.uom_type_id = i.uom_type_id
         WHERE s.open AND (NOT (w.id = ANY($3)) OR EXISTS (
             SELECT FROM allocation_line l WHERE l.supply_work_order_id=w.id
         )) ORDER BY w.id",
    )
    .bind(timezone)
    .bind(scheduled.into_iter().chain(ejected).flatten().copied().collect::<Vec<_>>())
    .bind(ejected.into_iter().flatten().copied().collect::<Vec<_>>())
    .fetch_all(&mut *db)
    .await?;

    let mut undated = BTreeMap::new();
    for row in rows {
        // Core requires each input to name an existing supply. A job with
        // no output left can still have material to consume.
        if row.quantity <= row.built_quantity && !jobs_with_inputs.contains(&row.id) {
            continue;
        }
        let rate = row
            .conversion_rate
            .ok_or_else(|| error::wrong_work_order_uom(&row.number, None, Some(row.uom_id)))?;
        let good = base_quantity(row.quantity, rate)?;
        let built = base_quantity(row.built_quantity, rate)?;
        let remaining = progress
            .jobs
            .get(&row.id)
            .map_or_else(|| (good - built).max(Decimal::ZERO), |j| j.work.good);
        let good = remaining + built;
        if remaining.is_zero() && !jobs_with_inputs.contains(&row.id) {
            continue;
        }
        // Keep a hard endpoint without a date or free output.
        let rejected = ejected.is_some_and(|ids| ids.contains(&row.id));
        let mut supply = out.receipt(
            SupplyType::WorkOrder,
            row.id,
            format!("order:{}", row.id),
            node(row.item_id, row.site_location_id, row.demand_pool_id),
            remaining,
            if rejected {
                None
            } else {
                row.planned_end_date.or(row.required_completion_date)
            },
        )?;
        if rejected {
            out.supplies.push(supply);
            continue;
        }
        supply.mrp_dates = row
            .mrp_start
            .zip(row.mrp_due)
            .map(|(start, due)| mrp_core::MrpDates { start, due });
        supply.wanted_date = before(row.required_completion_date, row.planned_end_date);
        supply.bom_id = row.bom_id.map(key);
        supply.received_qty = built;
        let start_qty = base_quantity(
            mrp_core::qty::in_work(row.start_qty, row.scrapped_quantity),
            rate,
        )?;
        if start_qty != good {
            supply.start_qty = Some(start_qty);
        }
        supply.started = !row.unstarted;
        supply.start_date = row.planned_start_date;
        if let Some(place) = out.schedule.get(&supply.id) {
            supply.start_date = Some(place.start);
            supply.revised_eta_date = Some(place.finish);
        }
        if let Some((start, end)) = row.planned_start_date.zip(row.planned_end_date) {
            let calendar = out
                .calendars
                .site(&supply.node.site_location_id)
                .map_err(error::receipt_schedule)?;
            // Only recorded progress shortens the planned interval.
            // Propagation moves the attainable start to the snapshot day.
            let today = out.snapshot.snapshot_date;
            let run_start = if row.unstarted || end < today {
                start
            } else {
                start.max(today)
            };
            supply.remaining_run_days = Some(working_days(&calendar, run_start, end)?);
            if !row.unstarted && end < today {
                // The planned interval is over, but the job is not. The rates give
                // the days that its open operations still need. Without rates, the
                // job counts with its whole planned interval.
                undated.insert(row.id, out.supplies.len());
            }
        } else {
            undated.insert(row.id, out.supplies.len());
        }
        out.supplies.push(supply);
    }
    // The schedule gives these jobs their times.
    if let Some(jobs) = scheduled {
        undated.retain(|id, _| !jobs.contains(id));
    }
    if !undated.is_empty() {
        estimate_durations(
            db,
            &undated,
            progress,
            &mut out.supplies,
            out.snapshot.capacity.is_some(),
        )
        .await?;
    }
    Ok(pending)
}

#[derive(sqlx::FromRow)]
struct Operation {
    id: Uuid,
    work_order_id: Uuid,
    conversion_rate: Option<Decimal>,
    #[sqlx(flatten)]
    duration: duration::Operation,
}

async fn undated_operations(
    db: &mut PgConnection,
    jobs: Vec<Uuid>,
) -> Result<Vec<Operation>, Error> {
    // Keep invalid rows even when a missing rate rules out an estimate.
    // Return NULL for invalid numbers so sqlx never decodes nonfinite decimals.
    Ok(sqlx::query_as::<_, Operation>(
        "WITH operations AS (
             SELECT o.id,o.work_order_id, o.line_number, o.number, o.work_center_id, o.uom_id,
                    o.run_rate IS NOT NULL AS has_rate,
                    CASE WHEN o.run_rate > 0 AND o.run_rate < 'Infinity' THEN o.run_rate END AS rate,
                    CASE WHEN o.setup_time IS NULL THEN 0
                         WHEN o.setup_time >= 0 AND o.setup_time < 'Infinity' THEN o.setup_time END AS setup,
                    bool_and(o.run_rate IS NOT NULL) OVER (PARTITION BY o.work_order_id) AS rated
             FROM work_order_operation o JOIN work_order_operation_status s ON s.id = o.status_id
             WHERE o.work_order_id = ANY($1) AND s.open
         )
         -- Only edit checks meet a site without a calendar. Runs have already stopped.
         SELECT o.work_order_id, o.number, o.work_center_id, o.id,
                coalesce(c.workday_mask, 127::smallint) AS workday_mask, u.conversion_rate,
                o.rate, o.setup
         FROM operations o JOIN work_order w ON w.id = o.work_order_id JOIN unit_of_measure wu ON wu.id=w.uom_id
         JOIN item i ON i.id = w.item_id
         LEFT JOIN unit_of_measure u ON u.id = coalesce(o.uom_id, w.uom_id)
                                    AND u.uom_type_id = i.uom_type_id
         LEFT JOIN location_calendar lc ON lc.site_location_id = w.site_location_id
         LEFT JOIN calendar c ON c.id = lc.calendar_id AND c.active
         WHERE o.rated OR (o.has_rate AND o.rate IS NULL) OR o.setup IS NULL
         ORDER BY o.work_order_id, o.line_number",
    )
    .bind(jobs)
    .fetch_all(db)
    .await?)
}

// Jobs that have operations, but no open one. A job without operations says nothing.
async fn finished_jobs(db: &mut PgConnection, jobs: Vec<Uuid>) -> Result<Vec<Uuid>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT o.work_order_id
         FROM work_order_operation o JOIN work_order_operation_status s ON s.id = o.status_id
         WHERE o.work_order_id = ANY($1)
         GROUP BY o.work_order_id HAVING NOT bool_or(s.open)",
    )
    .bind(jobs)
    .fetch_all(db)
    .await?)
}

/// Collects missing shifts of open jobs whose duration MRP must estimate.
///
/// Capacity planning needs no shifts for this estimate.
pub(super) async fn undated_faults(
    db: &mut PgConnection,
    timezone: &str,
    snapshot: &PlanningSnapshot,
    faults: &mut Vec<super::CatalogFault>,
) -> Result<(), Error> {
    let progress = crate::progress::Progress::read(db).await?;
    let mut ids = Vec::<Uuid>::new();
    for input in progress.parts(db, timezone, snapshot.snapshot_date).await? {
        if input.open
            && input.row.try_get::<NaiveDate, _>("need_date")? <= snapshot.calc_horizon_date
        {
            ids.push(input.row.try_get("work_order_id")?);
        }
    }
    let jobs = sqlx::query_scalar(
        "SELECT w.id FROM work_order w JOIN work_order_status s ON s.id = w.status_id
         WHERE s.open AND (w.planned_start_at IS NULL OR w.planned_end_at IS NULL)
           AND (w.quantity > w.built_quantity OR w.id=ANY($1))",
    )
    .bind(ids)
    .fetch_all(&mut *db)
    .await?;
    let rows = undated_operations(db, jobs).await?;
    let seconds = duration::weekly_seconds(db, rows.iter().map(|o| &o.duration)).await?;
    for row in &rows {
        for (rule, error) in row.duration.faults(&seconds, true) {
            faults.push(super::CatalogFault::new(
                "work order operation",
                &row.duration.number,
                rule,
                error,
            ));
        }
    }
    Ok(())
}

/// Replaces the duration of jobs without a usable planned interval.
///
/// A job with a planned interval in the past keeps it if the estimate fails.
/// Such a job has valid dates, so a missing shift must not stop the run.
/// If it has operations and none is open, it needs no more days.
async fn estimate_durations(
    db: &mut PgConnection,
    undated: &BTreeMap<Uuid, usize>,
    progress: &crate::progress::Progress,
    supplies: &mut [SupplyOccurrence],
    plan_capacity: bool,
) -> Result<(), Error> {
    let rows = undated_operations(db, undated.keys().copied().collect()).await?;
    let seconds = duration::weekly_seconds(db, rows.iter().map(|o| &o.duration)).await?;
    for id in finished_jobs(db, undated.keys().copied().collect()).await? {
        let supply = &mut supplies[undated[&id]];
        if supply.remaining_run_days.is_some() {
            supply.remaining_run_days = Some(0);
        }
    }
    for operations in rows.chunk_by(|a, b| a.work_order_id == b.work_order_id) {
        let first = &operations[0];
        let supply = &mut supplies[undated[&first.work_order_id]];
        let no_shifts = operations
            .iter()
            .any(|op| !op.duration.has_shifts(&seconds));
        if supply.remaining_run_days.is_some() {
            if !no_shifts && let Ok(days) = estimate(operations, progress, &seconds) {
                supply.remaining_run_days = Some(days);
            }
            continue;
        }
        if plan_capacity && no_shifts {
            // No legacy estimate for the job. Still reject invalid timing and units.
            for op in operations {
                op.duration.setup_and_rate()?;
                if op.conversion_rate.is_none() {
                    return Err(op.duration.invalid("incompatible operation unit"));
                }
            }
            continue;
        }
        supply.remaining_run_days = Some(estimate(operations, progress, &seconds)?);
    }
    Ok(())
}

// Working days that the open operations need for the units still to process.
fn estimate(
    operations: &[Operation],
    progress: &crate::progress::Progress,
    seconds: &BTreeMap<Uuid, Decimal>,
) -> Result<u32, Error> {
    let mut total = Decimal::ZERO;
    for op in operations {
        let units = if progress.jobs[&op.work_order_id].work.good.is_zero() {
            Decimal::ZERO
        } else {
            progress.steps[&op.id].0.units
        };
        let timing = op.duration.timing(seconds)?;
        let conversion = op
            .conversion_rate
            .ok_or_else(|| op.duration.invalid("incompatible operation unit"))?;
        // Divide by base units per operation unit and units per hour together
        // so a fractional operation quantity is never rounded separately.
        total = units
            .checked_mul(Decimal::from(3600))
            .and_then(|n| n.checked_div(conversion.checked_mul(timing.rate)?))
            .and_then(|n| n.checked_add(timing.setup))
            .and_then(|n| n.checked_mul(timing.workdays))
            .and_then(|n| n.checked_div(timing.weekly_seconds))
            .and_then(|n| total.checked_add(n))
            .ok_or_else(|| op.duration.invalid("duration out of range"))?;
    }
    let total = total.round_dp_with_strategy(9, RoundingStrategy::MidpointAwayFromZero);
    u32::try_from(total.ceil()).map_err(|_| operations[0].duration.invalid("duration out of range"))
}

async fn load_inputs(
    db: &mut PgConnection,
    timezone: &str,
    out: &mut Occurrences<'_>,
    pending: &mut Vec<Input>,
    scheduled: Option<&BTreeSet<Uuid>>,
    progress: &crate::progress::Progress,
) -> Result<BTreeSet<Uuid>, Error> {
    let mut rows = Vec::new();
    for input in progress
        .parts(db, timezone, out.snapshot.snapshot_date)
        .await?
    {
        if input.open {
            rows.push((input.row.try_get::<Uuid, _>("id")?, input));
        }
    }
    rows.sort_unstable_by_key(|r| r.0);
    let mut jobs_with_inputs = BTreeSet::new();
    for (_, input) in rows {
        let row = input.row;
        if let Some(jobs) = scheduled {
            let id = row.try_get("work_order_id")?;
            if !jobs.contains(&id) {
                continue;
            }
        }
        // A ratio alone is invalid even if the line also lacks an item.
        if let Some(line) = row.try_get::<Option<&str>, _>("ratio_line")? {
            return Err(error::posting_quantity(format!(
                "input {line} has positive quantity_per_unit but no expected_quantity"
            )));
        }
        let mut row = Input::from_row(&row)?;
        row.quantity = input.quantity;
        if scheduled.is_some() || row.need_date <= out.snapshot.calc_horizon_date {
            jobs_with_inputs.insert(row.work_order_id);
        } else if !row.referenced || row.quantity == Some(Decimal::ZERO) {
            // A rounded zero cannot take a reservation, but must still fail
            // validation if the job supplies current demand.
            pending.push(row);
            continue;
        }
        out.push_demand(row.into_demand()?);
    }
    Ok(jobs_with_inputs)
}

impl Input {
    pub(super) fn node(&self) -> PoolNodeKey {
        node(self.item_id, self.site_location_id, self.demand_pool_id)
    }

    pub(super) fn has_open_quantity(&self) -> bool {
        self.quantity.is_some_and(|q| q > Decimal::ZERO)
    }

    pub(super) fn into_demand(self) -> Result<DemandOccurrence, Error> {
        // Skipping an incompatible future input would free its reserved supply.
        let quantity = self.quantity.ok_or_else(|| {
            error::wrong_work_order_uom(
                &self.order_number,
                Some((self.operation_number, self.line_number)),
                self.uom_id,
            )
        })?;
        if quantity.is_zero() {
            return Err(error::quantity());
        }
        Ok(DemandOccurrence {
            durable_key: format!(
                "order:{}/{:010}/{:010}",
                self.work_order_id, self.operation_number, self.line_number
            ),
            demand: DemandRef::WorkOrderOperationLine(key(self.id)),
            node: self.node(),
            need_date: self.need_date,
            quantity,
            fulfilled_qty: Decimal::ZERO,
            priority: 0,
            enables_supply: Some(EnabledSupply::WorkOrder(key(self.work_order_id))),
            parent: None,
            bom_operation_line_id: self.bom_operation_line_id.map(key),
        })
    }
}

#[derive(sqlx::FromRow)]
struct Booking {
    firm_id: Uuid,
    job: Option<Uuid>,
    bom_operation_id: Uuid,
    work_center_id: Uuid,
    days: Vec<(NaiveDate, i64)>,
}

#[derive(sqlx::FromRow)]
struct Step {
    bom_operation_id: Option<Uuid>,
    firm: bool,
    id: Uuid,
    subsidiary_id: Uuid,
    receipt_date: Option<NaiveDate>,
    operation_id: Option<Uuid>,
    work_center_id: Option<Uuid>,
    number: String,
    bad_unit: bool,
    target_base: Decimal,
    remaining: Decimal,
    needs_setup: bool,
    rated: bool,
    rate: Option<Decimal>,
    setup: Option<Decimal>,
}

impl Step {
    fn timing(&self, center: Uuid, operation: Uuid) -> Result<CapacityOperation, Error> {
        let invalid = |reason| error::invalid_duration(&self.number, center, reason);
        Ok(CapacityOperation {
            bom_operation_id: key(operation),
            work_center_id: key(center),
            setup_s: self.setup.ok_or_else(|| invalid("invalid setup_time"))?,
            run_rate: self.rate.ok_or_else(|| invalid("invalid run_rate"))?,
        })
    }
}

type BookedDays = BTreeMap<Uuid, BTreeMap<NaiveDate, i64>>;

async fn load_bookings(
    db: &mut PgConnection,
    timezone: &str,
    scope: Option<&BTreeSet<Uuid>>,
    input: &mut CapacityInput,
    hours: &mut super::WorkHours<'_>,
    firms: &mut Vec<Uuid>,
) -> Result<BTreeMap<Uuid, BookedDays>, Error> {
    let mut converted = BTreeMap::<Uuid, BookedDays>::new();
    let bookings = sqlx::query_as::<_, Booking>(include_str!("capacity_stored.sql"))
        .bind(timezone)
        .fetch_all(&mut *db)
        .await?;
    for rows in bookings.chunk_by(|a, b| a.firm_id == b.firm_id) {
        let id = key(rows[0].job.unwrap_or(rows[0].firm_id));
        if hours.schedule.contains_key(&id) {
            continue;
        }
        // Converted jobs are selected below by their outstanding steps.
        if rows[0].job.is_none()
            && let Some(centers) = scope
            && !rows.iter().any(|s| centers.contains(&s.work_center_id))
        {
            continue;
        }
        // Even closed steps must agree with the original dates.
        if rows[0].job.is_some()
            && rows.windows(2).any(|pair| {
                pair[0]
                    .days
                    .last()
                    .zip(pair[1].days.first())
                    .is_some_and(|(end, start)| end.0 > start.0)
            })
        {
            continue;
        }
        if rows[0].job.is_none() {
            firms.push(rows[0].firm_id);
        }
        for booking in rows {
            let days = booking.days.iter().copied().collect();
            if let Some(job) = booking.job {
                converted
                    .entry(job)
                    .or_default()
                    .insert(booking.bom_operation_id, days);
            } else {
                let op = StoredOperation {
                    work_center_id: key(booking.work_center_id),
                    days,
                };
                if let Some(work) = &mut hours.stored {
                    work.entry(id.clone())
                        .or_default()
                        .insert(key(booking.bom_operation_id), op.clone());
                }
                input.stored_operations.push(op);
            }
        }
    }
    Ok(converted)
}

// Keep progress separate from the receipt and material calculations. The
// scheduler omits running steps, but their remaining time still occupies MRP
// capacity. A job can have work even when it supplies no more stock.
pub(super) async fn load_capacity(
    db: &mut PgConnection,
    options: &ExtractOptions,
    timezone: &str,
    mut hours: super::WorkHours<'_>,
    mut route_centers: BTreeSet<Uuid>,
    input: &mut CapacityInput,
    mut faults: Option<&mut Vec<super::CatalogFault>>,
) -> Result<(usize, Option<Vec<Uuid>>), Error> {
    let scope = if let Some(owner) = options.scope_subsidiary_id {
        // A route belongs to its revision's site. Existing work competes
        // at every center on that route, regardless of who owns the center.
        let ids = sqlx::query_scalar::<_, Uuid>(
            "SELECT w.id FROM work_center w JOIN location l ON l.id=w.site_location_id
             WHERE l.subsidiary_id=$1",
        )
        .bind(owner)
        .fetch_all(&mut *db)
        .await?;
        route_centers.extend(ids);
        Some(route_centers)
    } else {
        None
    };
    let mut calendars = scope.clone();
    if options.rows.sales.is_some() {
        // Without the stored orders, nobody has booked hours.
        return Ok((0, calendars.map(|ids| ids.into_iter().collect())));
    }

    let mut firms = Vec::new();
    let mut converted =
        load_bookings(db, timezone, scope.as_ref(), input, &mut hours, &mut firms).await?;
    let (ids, inputs, open, bad) = hours.progress.columns();
    let steps = sqlx::query_as::<_, Step>(concat!(
        include_str!("capacity_steps.sql"),
        ", progress AS (SELECT * FROM unnest($4::uuid[],$5::numeric[],$6::numeric[],$7::bool[]) AS p(work_operation_id,target_base,remaining,bad_unit))",
        include_str!("capacity_orders.sql")
    ))
    .bind(timezone)
    .bind(options.snapshot_at)
    .bind(firms).bind(ids).bind(inputs).bind(open).bind(bad)
    .fetch_all(db)
    .await?;

    let mut missing = 0;
    let mut add_order = |rows: &[Step]| -> Result<(), Error> {
        let first = &rows[0];
        // Extra centers needed for placement must not pull in unrelated jobs.
        if let Some(centers) = &scope
            && !rows.iter().any(|s| match s.work_center_id {
                Some(id) => centers.contains(&id),
                None => Some(s.subsidiary_id) == options.scope_subsidiary_id,
            })
        {
            return Ok(());
        }
        if let Some(step) = rows.iter().find(|s| s.bad_unit) {
            let Some(center) = step.work_center_id else {
                return Err(error::wrong_uom());
            };
            return Err(error::invalid_duration(
                &step.number,
                center,
                "incompatible quantity unit",
            ));
        }
        if let Some(place) = hours.schedule.get(&key(first.id)) {
            for step in rows {
                let (Some(center), Some(op)) = (step.work_center_id, step.operation_id) else {
                    continue;
                };
                let days = place.operations.get(&op).cloned().unwrap_or_default();
                if !days.is_empty() {
                    input.stored_operations.push(StoredOperation {
                        work_center_id: key(center),
                        days,
                    });
                }
            }
            return Ok(());
        }
        let Some(receipt_date) = first.receipt_date.filter(|_| rows.iter().all(|s| s.rated)) else {
            missing += 1;
            return Ok(());
        };
        let mut stored = if first.firm {
            None
        } else {
            converted.remove(&first.id)
        };
        let mut operations = Vec::new();
        let mut days = Vec::new();
        for step in rows {
            let (Some(center), Some(operation)) = (step.work_center_id, step.operation_id) else {
                unreachable!("a rated operation has an identity and work center");
            };
            let mut timing = step.timing(center, operation)?;
            if let Some(bookings) = &mut stored {
                let mut booked = bookings
                    .remove(&step.bom_operation_id.unwrap_or(operation))
                    .unwrap_or_default();
                let total = booked
                    .values()
                    .try_fold(0_i64, |a, b| a.checked_add(*b))
                    .ok_or_else(|| {
                        error::invalid_duration(&step.number, center, "duration out of range")
                    })?;
                // Compare the full duration before removing setup or progress.
                let planned = hours
                    .progress
                    .steps
                    .get(&operation)
                    .map_or(step.target_base, |(s, _)| s.planned);
                if timing.required_s(planned)? != total {
                    booked.clear();
                }
                days.push(booked);
            }
            if !step.needs_setup {
                timing.setup_s = Decimal::ZERO;
            }
            let remaining_s = timing.required_s(step.remaining)?;
            operations.push(RemainingOperation {
                work_center_id: timing.work_center_id,
                remaining_s,
            });
        }
        let prefix = if first.firm { "firm" } else { "work" };
        let order = ExistingOrder {
            id: ExtKey(format!("{prefix}:{}", first.id)),
            receipt_date,
            operations,
        };
        let before = input.existing_orders.len();
        if stored.is_some() {
            let start = input.stored_operations.len();
            input.add_started_order(order, days);
            if let Some(work) = &mut hours.stored {
                for (step, op) in rows.iter().zip(&input.stored_operations[start..]) {
                    if let Some(bom) = step.bom_operation_id {
                        work.entry(key(first.id))
                            .or_default()
                            .insert(key(bom), op.clone());
                    }
                }
            }
        } else {
            input.existing_orders.push(order);
        }
        if let Some(ids) = &mut calendars
            && input.existing_orders.len() > before
        {
            ids.extend(rows.iter().filter_map(|s| s.work_center_id));
        }
        Ok(())
    };
    for rows in steps.chunk_by(|a, b| (a.firm, a.id) == (b.firm, b.id)) {
        if let Err(error) = add_order(rows) {
            // A run stops here. An edit collects one error for each order.
            let Some(faults) = &mut faults else {
                return Err(error);
            };
            faults.push(super::CatalogFault::new("order", rows[0].id, "", error));
        }
    }
    if let Some(ids) = &calendars {
        // Reconstruction competes for hours at every center on its route.
        let keys: BTreeSet<_> = ids.iter().copied().map(key).collect();
        input
            .stored_operations
            .retain(|op| keys.contains(&op.work_center_id));
    }
    Ok((missing, calendars.map(|ids| ids.into_iter().collect())))
}
