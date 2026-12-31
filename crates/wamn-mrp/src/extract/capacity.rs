//! Daily station time and work center limits in the planning timezone.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, Days, NaiveDate, TimeDelta, Utc};
use mrp_core::{CapacityDay, CapacityInput, ExtKey, PlanningSnapshot, WorkCenterCapacity};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ExtractOptions, horizon, key, work_orders};
use crate::{Error, error};

#[derive(sqlx::FromRow)]
struct Day {
    work_center_id: Uuid,
    number: String,
    unlimited: bool,
    day: NaiveDate,
    station_s: i64,
    bucket_s: i64,
    open_s: i64,
    shared_resources: i64,
}

async fn days(
    db: &mut PgConnection,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    timezone: &str,
    exceptions: bool,
    centers: Option<&[Uuid]>,
    limit_pct: Option<Decimal>,
) -> Result<Vec<Day>, Error> {
    Ok(sqlx::query_as(concat!(
        "WITH capacity_options AS (
            SELECT $5::uuid[] AS centers, $6::numeric AS override_pct, false AS published
         )",
        include_str!("capacity_stations.sql"),
        include_str!("shift_bounds.sql"),
        include_str!("shift_intervals.sql"),
        ", local_dates AS (SELECT day, $3::text AS zone FROM dates)",
        include_str!("day_starts.sql"),
        include_str!("capacity_days.sql")
    ))
    .bind(start)
    .bind(end)
    .bind(timezone)
    .bind(exceptions)
    .bind(centers)
    .bind(limit_pct)
    .fetch_all(db)
    .await?)
}

/// Reads the open seconds of every work center in a normal week.
///
/// All active stations count. Closures and the capacity limits do not count.
///
/// # Errors
///
/// Returns database failures.
pub async fn open_weeks(db: &mut PgConnection) -> Result<BTreeMap<ExtKey, u64>, Error> {
    let mut centers = BTreeMap::new();
    for row in regular_days(db, None, None).await? {
        let open_s = u64::try_from(row.open_s);
        let open_s = open_s.map_err(|_| error::unknown("open seconds", row.open_s))?;
        *centers.entry(key(row.work_center_id)).or_default() += open_s;
    }
    Ok(centers)
}

async fn regular_days(
    db: &mut PgConnection,
    centers: Option<&[Uuid]>,
    limit_pct: Option<Decimal>,
) -> Result<Vec<Day>, Error> {
    // Any seven days in UTC give the regular wall-clock week without DST.
    let start = DateTime::UNIX_EPOCH;
    let end = start + TimeDelta::weeks(1);
    days(db, start, end, "UTC", false, centers, limit_pct).await
}

/// Reads the regular hours of the selected centers, or of every center.
/// The limit replaces the system limit, but not the limit of a work center.
pub(super) async fn regular_week(
    db: &mut PgConnection,
    centers: Option<&[Uuid]>,
    limit_pct: Option<Decimal>,
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<ExtKey, WorkCenterCapacity>, Error> {
    let week = regular_days(db, centers, limit_pct).await?;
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
    let mut hours = BTreeMap::new();
    for row in week {
        let center = hours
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
    Ok(hours)
}

pub(super) async fn load(
    db: &mut PgConnection,
    options: &ExtractOptions,
    timezone: &str,
    horizon: NaiveDate,
    route_centers: BTreeSet<Uuid>,
    warnings: &mut Vec<String>,
    hours: super::WorkHours<'_>,
) -> Result<(CapacityInput, usize), Error> {
    let mut input = CapacityInput::default();
    let (missing, centers) = work_orders::load_capacity(
        db,
        options,
        timezone,
        hours,
        route_centers,
        &mut input,
        None,
    )
    .await?;
    let centers = centers.as_deref();
    let limit_pct = options.capacity_limit_pct;
    input.work_centers = regular_week(db, centers, limit_pct, warnings).await?;
    for op in input.existing_orders.iter().flat_map(|job| &job.operations) {
        check_center(&input, &op.work_center_id)?;
    }
    if input.work_centers.is_empty() {
        return Ok((input, missing));
    }
    // Include the final day of the forward search. Beyond it, even distant
    // existing work uses the weekly pattern without dated exceptions.
    let end = horizon
        .checked_add_days(Days::new(1831))
        .ok_or_else(error::horizon)?;
    let end = sqlx::query_scalar("SELECT $1::date::timestamp AT TIME ZONE $2::text")
        .bind(end)
        .bind(timezone)
        .fetch_one(&mut *db)
        .await?;
    let start = options.snapshot_at;
    for row in days(db, start, end, timezone, true, centers, limit_pct).await? {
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
    Ok((input, missing))
}

pub(super) fn check_center(input: &CapacityInput, id: &ExtKey) -> Result<(), Error> {
    if let Some(center) = input.work_centers.get(id)
        && !center.unlimited
        && center.weekly.iter().all(|d| d.bucket_s == 0)
    {
        return Err(error::zero_capacity(&center.number));
    }
    Ok(())
}

pub(super) fn replenishing_revisions(snapshot: &PlanningSnapshot) -> BTreeSet<ExtKey> {
    let policies = horizon::route_policies(snapshot);
    // A selected revision can serve several items, including phantoms.
    snapshot
        .sources
        .iter()
        .filter(|source| {
            source.active
                && policies
                    .get(&(&source.item_id, &source.site_location_id))
                    .is_some_and(|p| p.replenishes_stock())
        })
        .filter_map(|source| source.bom_revision_id.clone())
        .collect()
}

pub(super) fn check(
    revisions: &BTreeSet<ExtKey>,
    input: &CapacityInput,
    orders: usize,
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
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
    if missing > 0 || orders > 0 {
        let routes_label = if missing == 1 { "route" } else { "routes" };
        let orders_label = if orders == 1 { "order" } else { "orders" };
        warnings.push(format!(
            "No hours booked for {missing} {routes_label} and {orders} {orders_label} due to missing operations, rates or receipt dates."
        ));
    }
    Ok(())
}
