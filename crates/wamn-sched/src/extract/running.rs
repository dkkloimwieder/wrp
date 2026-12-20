//! Actual resources and elapsed work for open executions.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sched_core::{
    ExtKey, LockedAssignment, LockedState, OrderRef, Resource, ResourceSelector, ResourceType,
    SchedOperation, SchedTime, SchedulingSnapshot, TimeInterval,
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Clock, Extracted, InvalidDataMessage, Orders, RunningOperation};
use crate::{
    Error,
    convert::{key, uuid},
    error,
};

/// Pick the earliest open execution before expanding the shift calendars.
pub(super) async fn load(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
) -> Result<BTreeMap<Uuid, RunningOperation>, Error> {
    let rows = sqlx::query(
        "WITH running AS (
             SELECT DISTINCT ON (o.id) o.id AS operation_id, e.id, e.started_at, e.work_center_id
             FROM production_execution_operation e
             JOIN production_execution h ON h.id = e.production_execution_id
             JOIN work_order_operation o ON o.id = e.work_order_operation_id
             JOIN work_order_operation_status os ON os.id = o.status_id
             JOIN work_order w ON w.id = o.work_order_id
             JOIN work_order_status ws ON ws.id = w.status_id
             WHERE ws.open AND os.open AND h.ended_at IS NULL
               AND e.ended_at IS NULL AND e.started_at <= $1
             ORDER BY o.id, e.started_at, e.number
         )
         SELECT e.operation_id, e.started_at,
                (SELECT min(v.occurred_at) FROM production_execution_event v
                 JOIN production_execution_event_type t ON t.id = v.type_id
                 WHERE v.production_execution_operation_id = e.id AND t.code = 'setup_completed'
                   AND v.occurred_at BETWEEN e.started_at AND $1) AS setup_at,
                ARRAY(SELECT r.id FROM sched_resource r WHERE r.work_center_id = e.work_center_id
                      UNION ALL
                      SELECT r.id FROM production_execution_operation_equipment m
                      JOIN sched_resource r ON r.equipment_id = m.equipment_id
                      WHERE m.production_execution_operation_id = e.id
                      UNION ALL
                      SELECT r.id FROM production_execution_operation_employee m
                      JOIN sched_resource r ON r.employee_id = m.employee_id
                      WHERE m.production_execution_operation_id = e.id ORDER BY id) AS candidates
         FROM running e ORDER BY e.operation_id",
    )
    .bind(snapshot_at)
    .fetch_all(db)
    .await?;
    let mut running = BTreeMap::new();
    for row in rows {
        running.insert(
            row.try_get("operation_id")?,
            RunningOperation {
                started_at: row.try_get("started_at")?,
                setup_at: row.try_get("setup_at")?,
                candidates: row.try_get("candidates")?,
            },
        );
    }
    Ok(running)
}

/// Count wall time or the open part of the phase before second zero.
fn elapsed(
    start: SchedTime,
    end: SchedTime,
    interruptible: bool,
    shifts: &[TimeInterval],
) -> Result<u64, Error> {
    if !interruptible {
        return Ok(end.0.abs_diff(start.0));
    }
    let mut seconds = 0_u64;
    for span in shifts {
        let left = start.max(span.start_at);
        let right = end.min(span.end_at);
        if left < right {
            seconds = seconds
                .checked_add(right.0.abs_diff(left.0))
                .ok_or_else(error::horizon)?;
        }
    }
    Ok(seconds)
}

pub(super) fn allowed<'a>(
    snapshot: &'a SchedulingSnapshot,
    selector: &'a ResourceSelector,
) -> Option<&'a [ExtKey]> {
    match selector {
        ResourceSelector::Specific(id) => Some(std::slice::from_ref(id)),
        ResourceSelector::Group { group_id, .. } => snapshot
            .resource_groups
            .iter()
            .find(|g| g.id == *group_id)
            .map(|g| g.member_resource_ids.as_slice()),
    }
}

fn choose<'a>(
    snapshot: &'a SchedulingSnapshot,
    exec: &RunningOperation,
    allowed: &[ExtKey],
) -> Option<&'a Resource> {
    let resource = |id: &ExtKey| snapshot.resources.iter().find(|r| &r.id == id);
    if exec.candidates.is_empty() {
        return allowed
            .iter()
            .filter_map(resource)
            .min_by_key(|r| &r.durable_key);
    }
    exec.candidates
        .iter()
        .filter_map(|id| resource(&key(*id)))
        .min_by_key(|r| {
            let rank = if allowed.contains(&r.id) {
                0
            } else {
                match r.resource_type {
                    ResourceType::Equipment => 1,
                    ResourceType::WorkCenter => 2,
                    _ => 3,
                }
            };
            (rank, &r.durable_key)
        })
}

pub(super) fn notice(
    snapshot: &SchedulingSnapshot,
    exec: &RunningOperation,
    op: &SchedOperation,
) -> Result<InvalidDataMessage, Error> {
    let permitted = op
        .requirements
        .iter()
        .find(|r| r.is_primary)
        .and_then(|r| allowed(snapshot, &r.selector))
        .unwrap_or_default();
    let resource = choose(snapshot, exec, permitted);
    let reason = match resource {
        Some(r) if exec.candidates.is_empty() => format!(
            "The operation is running, but its execution names no resource. The default resource is {}. This schedule does not hold the resource.", r.durable_key
        ),
        Some(r) => format!("The operation is running on {}. This schedule does not hold the resource.", r.durable_key),
        None => "The operation is running, and no resource is known for it. This schedule does not hold a resource.".into(),
    };
    Ok(InvalidDataMessage {
        reason,
        resource_id: resource.map(|r| uuid(&r.id)).transpose()?,
    })
}

pub(super) fn lock(clock: Clock, orders: &mut Orders, data: &mut Extracted) -> Result<(), Error> {
    if orders.running.is_empty() {
        return Ok(());
    }
    let snapshot = &data.snapshot;
    let calendars: BTreeMap<_, _> = snapshot
        .calendars
        .iter()
        .map(|c| (&c.calendar_id, &c.intervals))
        .collect();
    for order in &mut orders.rows {
        if !matches!(order.order_ref, OrderRef::WorkOrder(_)) {
            continue;
        }
        for op in &mut order.operations {
            let Some(exec) = orders.running.get(&uuid(&op.op_id)?) else {
                continue;
            };
            let primary = op
                .requirements
                .iter_mut()
                .find(|r| r.is_primary)
                .ok_or_else(|| {
                    error::unknown("primary requirement for operation", &op.durable_key)
                })?;
            let allowed = allowed(snapshot, &primary.selector)
                .ok_or_else(|| error::unknown("resource group for operation", &op.durable_key))?;
            let resource = choose(snapshot, exec, allowed)
                .ok_or_else(|| error::unknown("resource for running operation", &op.durable_key))?;
            if exec.candidates.is_empty() {
                data.warnings.push(format!(
                    "Running operation {} has no actual resource. Using {}.",
                    op.durable_key, resource.durable_key
                ));
            } else if !allowed.contains(&resource.id) {
                primary.selector = ResourceSelector::Specific(resource.id.clone());
            }

            let shifts = calendars[&resource.calendar_id];
            let start = clock.to_sched(exec.started_at)?;
            let setup_end = if op.base_setup_s == 0 {
                Some(start)
            } else {
                exec.setup_at.map(|at| clock.to_sched(at)).transpose()?
            };
            let split = setup_end.unwrap_or(SchedTime(0));
            op.lock = Some(LockedState::InProgress {
                actual_started_at: start,
                setup_complete: setup_end.is_some(),
                elapsed_setup_s: elapsed(start, split, op.setup_interruptible, shifts)?,
                elapsed_run_s: elapsed(split, SchedTime(0), op.run_interruptible, shifts)?,
                assignments: vec![LockedAssignment {
                    req_line_number: primary.line_number,
                    resource_id: resource.id.clone(),
                }],
            });
        }
    }
    Ok(())
}
