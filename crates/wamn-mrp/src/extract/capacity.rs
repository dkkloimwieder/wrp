//! Daily station time and work center limits in the planning timezone.

use std::collections::BTreeSet;

use chrono::{DateTime, Datelike, Days, NaiveDate, TimeDelta, Utc};
use mrp_core::{CapacityDay, CapacityInput, ExtKey, PlanningSnapshot, WorkCenterCapacity};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ExtractOptions, horizon, key};
use crate::{Error, error};

#[derive(sqlx::FromRow)]
struct Day {
    work_center_id: Uuid,
    number: String,
    unlimited: bool,
    day: NaiveDate,
    station_s: i64,
    bucket_s: i64,
    shared_resources: i64,
}

async fn days(
    db: &mut PgConnection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    timezone: &str,
    exceptions: bool,
    scope: Option<Uuid>,
) -> Result<Vec<Day>, Error> {
    Ok(sqlx::query_as(concat!(
        include_str!("capacity_stations.sql"),
        include_str!("shift_intervals.sql"),
        include_str!("capacity_days.sql")
    ))
    .bind(start)
    .bind(end)
    .bind(timezone)
    .bind(exceptions)
    .bind(scope)
    .fetch_all(db)
    .await?)
}

pub(super) async fn load(
    db: &mut PgConnection,
    options: &ExtractOptions,
    timezone: &str,
    horizon: NaiveDate,
    warnings: &mut Vec<String>,
) -> Result<CapacityInput, Error> {
    let mut input = CapacityInput::default();
    let scope = options.scope_subsidiary_id;
    // Any seven days in UTC give the regular wall-clock week without DST.
    let start = DateTime::UNIX_EPOCH;
    let week = days(db, start, start + TimeDelta::weeks(1), "UTC", false, scope).await?;
    if let Some(first) = week.first()
        && first.shared_resources > 0
    {
        let count = first.shared_resources;
        let subject = if count == 1 {
            "resource belongs"
        } else {
            "resources belong"
        };
        warnings.push(format!(
            "{count} {subject} to more than one work center. Each center counts the shared hours."
        ));
    }
    for row in week {
        let center = input
            .work_centers
            .entry(key(row.work_center_id))
            .or_insert_with(|| WorkCenterCapacity {
                number: row.number,
                unlimited: row.unlimited,
                weekly: Default::default(),
                dates: Default::default(),
            });
        let index = row.day.weekday() as usize;
        center.weekly[index] = CapacityDay {
            station_s: row.station_s,
            bucket_s: row.bucket_s,
        };
    }
    if input.work_centers.is_empty() {
        return Ok(input);
    }
    // Exclusive midnight after the last possible placement. Even infinite
    // calendar exceptions are clipped before expanding the individual days.
    let end = horizon
        .checked_add_days(Days::new(1831))
        .ok_or_else(error::horizon)?;
    let end = sqlx::query_scalar("SELECT $1::date::timestamp AT TIME ZONE $2::text")
        .bind(end)
        .bind(timezone)
        .fetch_one(&mut *db)
        .await?;
    for row in days(db, options.snapshot_at, end, timezone, true, scope).await? {
        let center = input
            .work_centers
            .get_mut(&key(row.work_center_id))
            .ok_or_else(|| error::unknown("work center", row.work_center_id))?;
        let day = CapacityDay {
            station_s: row.station_s,
            bucket_s: row.bucket_s,
        };
        if center.on(row.day) != day {
            center.dates.insert(row.day, day);
        }
    }
    Ok(input)
}

fn check_center(input: &CapacityInput, id: &ExtKey) -> Result<(), Error> {
    if let Some(center) = input.work_centers.get(id)
        && !center.unlimited
        && center.weekly.iter().all(|d| d.bucket_s == 0)
    {
        return Err(error::zero_capacity(&center.number));
    }
    Ok(())
}

fn check_routes(snapshot: &PlanningSnapshot, input: &CapacityInput) -> Result<usize, Error> {
    let policies = horizon::route_policies(snapshot);
    // A selected revision can serve several items, including phantoms.
    let revisions: BTreeSet<_> = snapshot
        .sources
        .iter()
        .filter(|source| {
            source.active
                && policies
                    .get(&(&source.item_id, &source.site_location_id))
                    .is_some_and(|p| p.replenishes_stock())
        })
        .filter_map(|source| source.bom_revision_id.as_ref())
        .collect();
    let mut missing = 0;
    for revision in revisions {
        if let Some(operations) = input.routes.get(revision) {
            for operation in operations {
                check_center(input, &operation.work_center_id)?;
            }
        } else {
            missing += 1;
        }
    }
    Ok(missing)
}

pub(super) async fn check(
    db: &mut PgConnection,
    snapshot: &PlanningSnapshot,
    input: &CapacityInput,
    scope: Option<Uuid>,
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
    let missing = check_routes(snapshot, input)?;
    // A null list means the whole order lacks usable timing. Check only
    // operations with remaining work, including those running right now.
    let rows = sqlx::query_scalar::<_, Option<Vec<Uuid>>>(concat!(
        include_str!("capacity_steps.sql"),
        include_str!("operation_progress.sql"),
        include_str!("capacity_orders.sql")
    ))
    .bind(scope)
    .fetch_all(db)
    .await?;
    let mut orders = 0;
    for centers in rows {
        if let Some(ids) = centers {
            for id in ids {
                check_center(input, &key(id))?;
            }
        } else {
            orders += 1;
        }
    }
    if missing > 0 || orders > 0 {
        let routes_label = if missing == 1 { "route" } else { "routes" };
        let orders_label = if orders == 1 { "order" } else { "orders" };
        warnings.push(format!(
            "No hours booked for {missing} {routes_label} and {orders} {orders_label} due to missing operations, rates or receipt dates."
        ));
    }
    Ok(())
}
