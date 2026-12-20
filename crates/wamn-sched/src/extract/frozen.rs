//! Preserve bookings from the applied schedule for unstarted work.

use std::collections::BTreeMap;

use sched_core::{BookingPhase, LockedBooking, LockedState, OrderRef, SchedTime};
use sqlx::{PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

use super::{Clock, Extracted, Orders, running};
use crate::{
    Error,
    convert::{key, uuid},
    error,
};

async fn candidates(
    db: &mut PgConnection,
    clock: Clock,
    respect_fence: bool,
) -> Result<BTreeMap<Uuid, Vec<PgRow>>, Error> {
    let rows = sqlx::query(
        "SELECT o.id, s.scheduled_start_at, s.scheduled_end_at,
                b.req_line_number, b.resource_id, b.phase, b.quantity,
                b.segment_start_at, b.segment_end_at, r.active
         FROM sched_planning_control c
         CROSS JOIN work_order_operation o
         JOIN work_order w ON w.id = o.work_order_id
         LEFT JOIN sched_site_policy site ON site.site_location_id = w.site_location_id
         LEFT JOIN sched_work_order_operation_policy p ON p.work_order_operation_id = o.id
         LEFT JOIN sched_order a ON a.sched_run_id = c.applied_run_id AND a.work_order_id = w.id
         LEFT JOIN sched_operation_schedule s
           ON s.sched_run_id = a.sched_run_id AND s.sched_order_id = a.id
          AND s.work_order_operation_id = o.id
          AND s.status IN ('scheduled', 'locked')
          AND s.scheduled_start_at = o.planned_start_at AND s.scheduled_end_at = o.planned_end_at
         LEFT JOIN sched_resource_booking b
           ON b.sched_run_id = s.sched_run_id AND b.operation_schedule_id = s.id
         LEFT JOIN sched_resource r ON r.id = b.resource_id
         WHERE c.singleton_key
           AND (p.locked OR ($2 AND site.frozen_time_fence_s > 0
                AND s.scheduled_start_at >= $1
                AND s.scheduled_start_at < $1 + site.frozen_time_fence_s * interval '1 second'
                AND s.scheduled_end_at > $1))
           AND NOT EXISTS (SELECT FROM production_execution_operation e
                           WHERE e.work_order_operation_id = o.id AND e.started_at IS NOT NULL)
         ORDER BY o.id, b.segment_start_at",
    )
    .bind(clock.snapshot_at)
    .bind(respect_fence)
    .fetch_all(db)
    .await?;
    let mut candidates = BTreeMap::<_, Vec<_>>::new();
    for row in rows {
        candidates.entry(row.try_get("id")?).or_default().push(row);
    }
    Ok(candidates)
}

pub(super) async fn lock(
    db: &mut PgConnection,
    clock: Clock,
    respect_fence: bool,
    orders: &mut Orders,
    data: &mut Extracted,
) -> Result<(), Error> {
    let candidates = candidates(db, clock, respect_fence).await?;
    if candidates.is_empty() {
        return Ok(());
    }
    for order in &mut orders.rows {
        if !matches!(order.order_ref, OrderRef::WorkOrder(_)) {
            continue;
        }
        'operation: for op in &mut order.operations {
            let Some(rows) = candidates.get(&uuid(&op.op_id)?) else {
                continue;
            };
            let mut warn = |reason: &str| {
                data.warnings.push(format!(
                    "Cannot freeze order {}, operation {}. {reason}",
                    order.durable_key, op.durable_key
                ));
            };
            let Some(start_at) = rows[0].try_get("scheduled_start_at")? else {
                warn("No matching applied schedule.");
                continue;
            };
            let start_at = clock.to_sched(start_at)?;
            let end_at = clock.to_sched(rows[0].try_get("scheduled_end_at")?)?;
            if end_at <= SchedTime(0) {
                warn("The applied operation has ended.");
                continue;
            }
            let primary = op.requirements.iter().find(|req| req.is_primary);
            let allowed = primary.and_then(|req| running::allowed(&data.snapshot, &req.selector));
            let mut bookings = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(resource) = row.try_get("resource_id")? else {
                    warn("The applied operation has no booking.");
                    continue 'operation;
                };
                if !row.try_get::<bool, _>("active")? {
                    warn("The booked resource is inactive.");
                    continue 'operation;
                }
                let resource_id = key(resource);
                let req_line_number = row.try_get("req_line_number")?;
                if primary.is_none_or(|req| req.line_number != req_line_number)
                    || allowed.is_none_or(|ids| !ids.contains(&resource_id))
                {
                    warn("The booking no longer matches the primary requirement.");
                    continue 'operation;
                }
                bookings.push(LockedBooking {
                    req_line_number,
                    resource_id,
                    phase: match row.try_get("phase")? {
                        "setup" => BookingPhase::Setup,
                        "run" => BookingPhase::Run,
                        other => return Err(error::unknown("booking phase", other)),
                    },
                    quantity: u32::try_from(row.try_get::<i32, _>("quantity")?)
                        .map_err(|_| error::quantity(&op.durable_key))?,
                    start_at: clock.to_sched(row.try_get("segment_start_at")?)?,
                    end_at: clock.to_sched(row.try_get("segment_end_at")?)?,
                });
            }
            op.lock = Some(LockedState::FrozenSchedule {
                start_at,
                end_at,
                bookings,
            });
        }
    }
    Ok(())
}
