//! Collect resource errors that the scheduler would report only during a run.

use std::collections::BTreeSet;

use chrono::{DateTime, TimeDelta, Utc};
use sched_core::StaticSchedule;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Clock, calendars, resources};
use crate::{Error, error};

/// Calendar days in which an active resource needs working time.
const HORIZON_DAYS: i64 = 180;

/// One scheduling error of the stored catalog.
#[derive(Debug)]
pub struct CatalogFault {
    /// Record and rule, equal before and after an edit even if the message differs.
    pub key: String,
    /// The error that stops the run or removes the resource from it.
    pub error: Error,
}

impl CatalogFault {
    pub(super) fn new(key: String, error: Error) -> Self {
        Self { key, error }
    }
}

/// Collects resource errors that stop a run or remove a resource without a message.
///
/// Checks the calendar and the working time of each active resource. Checks
/// the resource of each routing step in the given BOM revisions, in open firm
/// orders and in the published plan. Other step errors are not part of the
/// result, because a run keeps the order and reports them with it.
///
/// # Errors
///
/// Returns database failures only. Any other failure is part of the result.
pub async fn catalog_faults(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
    revisions: &[Uuid],
) -> Result<Vec<CatalogFault>, Error> {
    let mut faults = Vec::new();
    match collect(db, Clock::new(snapshot_at), revisions, &mut faults).await {
        Err(error) if !error.is_database() => {
            faults.push(CatalogFault::new("schedule".into(), error));
        }
        result => result?,
    }
    Ok(faults)
}

async fn collect(
    db: &mut PgConnection,
    clock: Clock,
    revisions: &[Uuid],
    faults: &mut Vec<CatalogFault>,
) -> Result<(), Error> {
    let end = clock
        .snapshot_at
        .checked_add_signed(TimeDelta::days(HORIZON_DAYS))
        .ok_or_else(error::horizon)?;
    let timezone: String =
        sqlx::query_scalar("SELECT timezone FROM system_setting WHERE singleton_key")
            .fetch_one(&mut *db)
            .await?;
    // Reject an end outside the range of the scheduler.
    clock.to_sched(end)?;
    let mut schedule = StaticSchedule {
        calendars: calendars::load(db, clock, &timezone, end).await?,
        ..StaticSchedule::default()
    };
    let closed: BTreeSet<_> = schedule
        .calendars
        .iter()
        .filter(|c| c.intervals.is_empty())
        .map(|c| c.calendar_id.clone())
        .collect();
    let centers = resources::load(db, clock, &mut schedule, Some(faults)).await?;
    for resource in &schedule.resources {
        if closed.contains(&resource.calendar_id) {
            faults.push(CatalogFault::new(
                format!("resource {}", resource.id.0),
                error::no_working_time(&resource.durable_key),
            ));
        }
    }
    let steps = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT o.id, o.number, c.number
         FROM bom_operation o
         JOIN bom_operation_status s ON s.id = o.status_id
         JOIN work_center c ON c.id = o.work_center_id
         WHERE s.code = 'active' AND o.work_center_id <> ALL($1)
           AND NOT EXISTS (
               SELECT FROM sched_bom_operation_resource_req r WHERE r.bom_operation_id = o.id
           )
           AND (o.bom_revision_id = ANY($2) OR EXISTS (
               SELECT FROM mrp_firm_planned_order f
               WHERE f.status = 'firmed' AND f.order_type = 'work'
                 AND f.bom_revision_id = o.bom_revision_id
           ) OR EXISTS (
               SELECT FROM mrp_planning_control p
               JOIN mrp_planned_order m ON m.mrp_run_id = p.authoritative_run_id
               WHERE m.order_type = 'work' AND m.bom_revision_id = o.bom_revision_id
           ))
         ORDER BY o.id",
    )
    .bind(centers.keys().copied().collect::<Vec<_>>())
    .bind(revisions)
    .fetch_all(db)
    .await?;
    for (id, operation, center) in steps {
        faults.push(CatalogFault::new(
            format!("step {id}"),
            error::missing_resource(&operation, &center),
        ));
    }
    Ok(())
}
