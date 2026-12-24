//! Start data of a simulation from one read-only transaction.
//!
//! Policies with the same planning settings share one long extraction. It
//! covers every planning day of the run. Everything that the simulation does
//! not support is found here, before the first trial.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use chrono::{DateTime, Days, NaiveDate, Utc};
use cost_core::{CostInput, StandardCosts, standard_costs};
use mrp_core::{
    DemandRef, ExtKey, NodeKey, PlanError, PlanningSnapshot, PoolNodeKey, SourceType, SupplyType,
    horizon,
};
use rust_decimal::Decimal;
use sched_core::{ResourceSelector, SchedTime, StaticSchedule};
use sim_core::SimError;
use sim_core::assign::{RouteLine, Routes};
use sim_core::basis::{CostBasis, Period, StationCalendar};
use sim_core::calendar::{ClockDay, SimClock};
use sim_core::engine::Names;
use sim_core::input::{FactoryData, PlanningInputs, SalesDetails, StartData};
use sim_core::settings::{CombineDays, Policy};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;
use wamn_mrp::extract::{cost_input, cost_snapshot};
use wamn_mrp::{ExtractOptions, extract_on};
use wamn_sched::static_on;

use crate::error::{self, StartFault};
use crate::{Error, simulation::Simulation};

/// Names in one message.
const NAME_LIMIT: usize = 10;
/// Days after the run in which every site must have a working day.
const CLOSED_DAYS: u32 = 366;
/// Longest time after the run that the calendars cover.
const MAX_MARGIN_DAYS: u32 = 3_660;
/// Active stations of each work center. As in the scheduler, a group replaces
/// the own resource of a work center.
const STATIONS: &str =
    "SELECT DISTINCT w.id AS work_center_id, r.id AS resource_id FROM work_center w
     LEFT JOIN sched_resource_group g ON g.work_center_id = w.id
     LEFT JOIN sched_resource_group_member m ON m.group_id = g.id
     JOIN sched_resource r ON r.active
      AND (r.id = m.resource_id OR (g.id IS NULL AND r.work_center_id = w.id))";

/// Reads and checks everything that a simulation needs.
///
/// Opens one read-only transaction, so all policies see the same data. Reads
/// again with a longer range until it covers the calculation horizon of the
/// last plan.
///
/// # Errors
///
/// Returns [invalid start data](Error::is_invalid_start) with
/// [every fault](Error::start_faults) for orders and stock that the
/// simulation does not support, for missing costs, for unclear routes and for
/// work centers without an open station.
/// Other invalid catalog data gives the error of MRP or of the scheduler.
/// Also fails if the planning time zone changed since the preparation.
pub async fn start_data(pool: &PgPool, simulation: &Simulation) -> Result<StartData, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let data = read(&mut tx, simulation).await?;
    tx.commit().await?;
    Ok(data)
}

/// Planning settings that change the extraction.
#[derive(Debug, Clone, PartialEq)]
struct PlanningSettings {
    display_horizon_days: u32,
    combine_days: Option<CombineDays>,
    plan_capacity: Option<bool>,
    capacity_limit_pct: Option<Decimal>,
    capacity_buffer_days: Option<u32>,
    forecast_scenario: String,
}

impl PlanningSettings {
    fn new(policy: &Policy) -> Self {
        Self {
            display_horizon_days: policy.display_horizon_days,
            combine_days: policy.combine_days,
            plan_capacity: policy.plan_capacity,
            capacity_limit_pct: policy.capacity_limit_pct,
            capacity_buffer_days: policy.capacity_buffer_days,
            forecast_scenario: policy.forecast_scenario.clone(),
        }
    }

    fn options(&self, snapshot_at: DateTime<Utc>) -> ExtractOptions {
        ExtractOptions {
            plan_capacity: self.plan_capacity,
            combine_days: self.combine_days.map(|combine| match combine {
                CombineDays::Item => wamn_mrp::CombineDays::Item,
                CombineDays::Days(days) => wamn_mrp::CombineDays::Days(days),
            }),
            display_horizon_days: self.display_horizon_days,
            forecast_scenario: self.forecast_scenario.clone(),
            capacity_limit_pct: self.capacity_limit_pct,
            capacity_buffer_days: self.capacity_buffer_days,
            ..ExtractOptions::new(snapshot_at)
        }
    }
}

/// One extraction for all planning days of its policies.
struct Group {
    settings: PlanningSettings,
    days: BTreeSet<NaiveDate>,
}

/// A long snapshot with the calculation horizon of each planning day.
struct Long {
    snapshot: PlanningSnapshot,
    horizons: BTreeMap<NaiveDate, NaiveDate>,
    warnings: Vec<String>,
    /// Reason why MRP refuses the first plan. Another fault can explain it better.
    refused: Option<PlanError>,
}

async fn read(db: &mut PgConnection, simulation: &Simulation) -> Result<StartData, Error> {
    let settings = simulation.settings();
    let timezone: String =
        sqlx::query_scalar("SELECT timezone FROM system_setting WHERE singleton_key")
            .fetch_one(&mut *db)
            .await?;
    if timezone != simulation.timezone() {
        return Err(error::timezone_changed(simulation.timezone(), &timezone));
    }
    let start_at = midnight(db, &timezone, settings.start_date).await?;
    let mut faults = operational_faults(db, start_at).await?;

    let mut groups: Vec<Group> = Vec::new();
    let mut group_of = Vec::with_capacity(settings.policies.len());
    for policy in &settings.policies {
        let planning = PlanningSettings::new(policy);
        let found = groups.iter().position(|group| group.settings == planning);
        let index = found.unwrap_or(groups.len());
        if found.is_none() {
            groups.push(Group {
                settings: planning,
                days: BTreeSet::new(),
            });
        }
        groups[index].days.extend(settings.replan_dates(policy));
        group_of.push(index);
    }
    let mut longs = Vec::with_capacity(groups.len());
    for group in &groups {
        match read_long(db, group, start_at).await {
            Ok(long) => longs.push(long),
            // An open order can be the reason of this error, so name all of them.
            Err(_) if !faults.is_empty() => return Err(error::invalid_start(faults)),
            Err(error) => return Err(error),
        }
    }
    let Some(first) = longs.first() else {
        return Err(error::no_policy());
    };
    faults.extend(snapshot_faults(&first.snapshot));

    let last = longs.iter().map(|long| long.snapshot.calc_horizon_date);
    let last = last.max().unwrap_or(settings.start_date);
    let costed = cost_snapshot(db, &timezone, settings.start_date, last).await?;
    let costs = cost_input(db, &costed).await?;
    let (costed, costs, standard) = blocking(move || {
        let standard = standard_costs(&costed, &costs);
        (costed, costs, standard)
    })
    .await?;
    for long in &longs {
        faults.extend(revision_faults(db, long, &costs.names).await?);
    }
    let revisions = made_revisions(&longs);
    faults.extend(route_faults(db, &revisions).await?);
    faults.extend(missing_stations(db, &revisions).await?);
    let standard = match standard {
        Ok(standard) => standard,
        Err(errors) => {
            let texts = errors.faults().iter();
            faults.extend(texts.map(|fault| StartFault::new("cost", 1, fault.message.clone())));
            faults.dedup();
            return Err(error::invalid_start(faults));
        }
    };
    faults.extend(value_faults(&first.snapshot, &standard, &costs));
    let margin = margin_days(&first.snapshot);
    faults.dedup();
    if !faults.is_empty() {
        return Err(error::invalid_start(faults));
    }
    if let Some(error) = longs.iter_mut().find_map(|long| long.refused.take()) {
        return Err(SimError::from(error).into());
    }

    let end = settings.end_date().unwrap_or(settings.start_date);
    let end = end.checked_add_days(Days::new(margin.into()));
    let end = end.map_or(last, |end| end.max(last)).succ_opt();
    let end = end.ok_or_else(|| error::out_of_range("the last date of the simulation"))?;
    let end_at = midnight(db, &timezone, end).await?;
    let schedule = static_on(db, start_at, end_at, &revisions).await?;
    if let Some(fault) = closed_stations(db, &schedule).await? {
        return Err(error::invalid_start(vec![fault]));
    }
    let clock = clock(db, &timezone, settings.start_date, start_at, &schedule).await?;
    let stations = stations(db, &schedule).await?;
    let details = sales_details(db).await?;
    let pools = pools(db).await?;
    let lines = route_lines(db, &longs, &schedule).await?;

    let settings = settings.clone();
    blocking(move || {
        let ids: Vec<_> = schedule
            .resources
            .iter()
            .map(|row| row.id.clone())
            .collect();
        let mut warnings = BTreeSet::new();
        let mut processing_days = BTreeMap::new();
        let mut inputs = Vec::with_capacity(longs.len());
        for long in longs {
            for policy in long
                .snapshot
                .policies
                .iter()
                .filter(|p| p.gr_processing_days > 0)
            {
                let node = NodeKey {
                    item_id: policy.item_id.clone(),
                    site_location_id: policy.site_location_id.clone(),
                };
                processing_days.insert(node, policy.gr_processing_days);
            }
            warnings.extend(long.warnings);
            inputs.push(Arc::new(PlanningInputs::new(
                long.snapshot,
                &details,
                long.horizons,
                ids.clone(),
            )?));
        }
        let period = Period::new(&clock, &settings)?;
        let basis = CostBasis::new(&costed, &costs.unit_costs, &standard, &stations, period)?;
        let numbers = |names: BTreeMap<ExtKey, cost_core::Name>| {
            let rows = names.into_iter();
            rows.map(|(id, name)| (id, name.number)).collect()
        };
        let routes = Routes {
            operations: schedule
                .operations
                .iter()
                .map(|(id, route)| (ExtKey(id.0.clone()), route.len()))
                .collect(),
            lines,
        };
        Ok(StartData {
            policies: group_of
                .iter()
                .map(|index| inputs[*index].clone())
                .collect(),
            settings,
            factory: FactoryData {
                clock,
                schedule,
                routes,
                processing_days,
                names: Names {
                    items: numbers(costs.names.items),
                    sites: numbers(costs.names.sites),
                },
                pools,
            },
            basis,
            warnings: warnings.into_iter().collect(),
        })
    })
    .await?
}

/// Runs a long calculation outside the threads of the database sessions.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => Ok(result),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => Err(error::task(&error)),
        },
    }
}

/// Returns the later of two midnights, as the MRP and scheduling runs do.
async fn midnight(
    db: &mut PgConnection,
    timezone: &str,
    date: NaiveDate,
) -> Result<DateTime<Utc>, Error> {
    let at = sqlx::query_scalar("SELECT $1::date::timestamp AT TIME ZONE $2::text")
        .bind(date)
        .bind(timezone)
        .fetch_one(db)
        .await?;
    Ok(at)
}

async fn read_long(
    db: &mut PgConnection,
    group: &Group,
    start_at: DateTime<Utc>,
) -> Result<Long, Error> {
    let display = u64::from(group.settings.display_horizon_days);
    let mut days = Vec::with_capacity(group.days.len());
    for day in &group.days {
        let shown = day.checked_add_days(Days::new(display));
        days.push((
            *day,
            shown.ok_or_else(|| error::out_of_range("the display horizon"))?,
        ));
    }
    let days = Arc::new(days);
    let mut options = group.settings.options(start_at);
    options.read_through = days.last().map(|(_, shown)| *shown);
    loop {
        let read = extract_on(db, &options).await?;
        let covered = read.snapshot.calc_horizon_date;
        let shared = days.clone();
        let (mut snapshot, horizons) = blocking(move || {
            // The last days need the longest range in most catalogs.
            let probe = &shared[shared.len().saturating_sub(7)..];
            let mut horizons = calculate(&read.snapshot, probe);
            if horizons
                .as_ref()
                .is_ok_and(|h| h.iter().all(|date| *date <= covered))
            {
                horizons = calculate(&read.snapshot, &shared);
            }
            (read, horizons)
        })
        .await?;
        let horizons = horizons?;
        let needed = horizons.iter().copied().max().unwrap_or(covered);
        if needed > covered {
            options.read_through = Some(needed);
            continue;
        }
        // The first plan checks the complete data with its own dates.
        let through = snapshot.snapshot.calc_horizon_date;
        if let (Some((day, shown)), Some(end)) = (days.first(), horizons.first()) {
            let data = &mut snapshot.snapshot;
            (data.snapshot_date, data.display_horizon_date) = (*day, *shown);
            data.calc_horizon_date = *end;
        }
        let (snapshot, refused) = blocking(move || {
            let refused = mrp_core::validate(&snapshot.snapshot).err();
            snapshot.snapshot.calc_horizon_date = through;
            (snapshot, refused)
        })
        .await?;
        return Ok(Long {
            snapshot: snapshot.snapshot,
            horizons: days.iter().map(|(day, _)| *day).zip(horizons).collect(),
            warnings: snapshot.warnings,
            refused,
        });
    }
}

/// Calculates the horizon of every day, on all processors.
fn calculate(
    snapshot: &PlanningSnapshot,
    days: &[(NaiveDate, NaiveDate)],
) -> Result<Vec<NaiveDate>, SimError> {
    let processors = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let size = days.len().div_ceil(processors).max(1);
    let parts: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = days
            .chunks(size)
            .map(|part| {
                scope.spawn(|| horizon::calculation_horizons(snapshot, part.iter().copied()))
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| match thread.join() {
                Ok(result) => result,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    let mut horizons = Vec::with_capacity(days.len());
    for part in parts {
        horizons.extend(part?);
    }
    Ok(horizons)
}

// ---- Checks ----

fn names(names: impl IntoIterator<Item = String>) -> (u64, String) {
    let all: BTreeSet<_> = names.into_iter().collect();
    let shown: Vec<_> = all.iter().take(NAME_LIMIT).map(String::as_str).collect();
    let mut text = shown.join(", ");
    if all.len() > NAME_LIMIT {
        text += &format!(" and {} more", all.len() - NAME_LIMIT);
    }
    (u64::try_from(all.len()).unwrap_or(u64::MAX), text)
}

/// Counts the orders that a simulation cannot take over.
async fn operational_faults(
    db: &mut PgConnection,
    start_at: DateTime<Utc>,
) -> Result<Vec<StartFault>, Error> {
    let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(concat!(
        "WITH reservations AS (",
        include_str!("../../wamn-mrp/src/extract/active_allocation_lines.sql"),
        ")
         SELECT (SELECT count(*) FROM work_order w JOIN work_order_status s ON s.id = w.status_id
                 WHERE s.open),
                (SELECT count(*) FROM mrp_firm_planned_order WHERE status = 'firmed'),
                (SELECT count(*) FROM transfer_order_line l
                 JOIN transfer_order h ON h.id = l.transfer_order_id
                 JOIN transfer_order_status hs ON hs.id = h.status_id
                 JOIN transfer_order_line_status ls ON ls.id = l.status_id
                 WHERE hs.open AND ls.open
                   AND (l.quantity > l.fulfilled_quantity OR l.fulfilled_quantity > l.received_quantity)),
                (SELECT count(*) FROM reservations),
                (SELECT count(*) FROM sched_setup_matrix)"
    ))
    .bind(start_at)
    .fetch_one(db)
    .await?;
    let (work, firm, transfers, reservations, setups) = counts;
    let rows = [
        ("open work orders", work),
        ("firm planned orders", firm),
        ("open transfer order lines", transfers),
        ("active reservations", reservations),
        ("setup times that depend on the order of the work", setups),
    ];
    Ok(rows
        .into_iter()
        .filter_map(|(subject, count)| {
            let count = u64::try_from(count).ok().filter(|count| *count > 0)?;
            let text = format!("The database has {count} {subject}. The simulation needs none.");
            Some(StartFault::new(subject, count, text))
        })
        .collect())
}

/// Finds stock and purchases that the loop cannot treat.
fn snapshot_faults(snapshot: &PlanningSnapshot) -> Vec<StartFault> {
    let mut faults = Vec::new();
    let lots: BTreeSet<_> = snapshot
        .opening_stock
        .iter()
        .flat_map(|row| row.expiring.keys())
        .collect();
    if !lots.is_empty() {
        let (count, text) = names(lots.into_iter().map(|id| id.0.clone()));
        let text = format!(
            "{count} lots of usable stock have an expiration date: {text}. The simulation needs none."
        );
        faults.push(StartFault::new(
            "stock with an expiration date",
            count,
            text,
        ));
    }
    let start = snapshot.snapshot_date;
    let late = snapshot.supplies.iter().filter(|row| {
        matches!(
            row.supply_type,
            SupplyType::PurchaseOrderLine | SupplyType::PurchaseOrderLineRelease
        ) && row.fixed_receipt_date.is_none_or(|date| date < start)
    });
    let (count, text) = names(late.map(|row| {
        let date = row.fixed_receipt_date;
        let date = date.map_or_else(|| "no date".to_owned(), |date| date.to_string());
        let key = row.durable_key.trim_start_matches("order:");
        format!("{key} ({date})")
    }));
    if count > 0 {
        let text = format!(
            "{count} open purchases have no receipt date from {start} on: {text}. They never arrive."
        );
        faults.push(StartFault::new(
            "open purchases without a usable date",
            count,
            text,
        ));
    }
    faults
}

/// Finds stock and purchases without a standard cost.
fn value_faults(
    snapshot: &PlanningSnapshot,
    standard: &StandardCosts,
    costs: &CostInput,
) -> Option<StartFault> {
    let stock = snapshot.opening_stock.iter().map(|row| &row.node);
    let orders = snapshot.supplies.iter().map(|row| &row.node);
    let missing = stock.chain(orders).filter(|node| {
        let node = NodeKey {
            item_id: node.item_id.clone(),
            site_location_id: node.site_location_id.clone(),
        };
        !standard.preferred.contains_key(&node)
    });
    let (count, text) = names(missing.map(|node| place(&costs.names, node)));
    (count > 0).then(|| {
        let text = format!(
            "{count} items in stock or on order have no source, so they have no standard cost: {text}."
        );
        StartFault::new("stock without a cost", count, text)
    })
}

fn number<'a>(names: &'a BTreeMap<ExtKey, cost_core::Name>, id: &'a ExtKey) -> &'a str {
    names.get(id).map_or(&id.0, |name| &name.number)
}

fn place(names: &cost_core::Names, node: &PoolNodeKey) -> String {
    let item = number(&names.items, &node.item_id);
    let site = number(&names.sites, &node.site_location_id);
    format!("{item} at {site}")
}

/// Finds make sources that have no single BOM revision for the whole range.
async fn revision_faults(
    db: &mut PgConnection,
    long: &Long,
    names: &cost_core::Names,
) -> Result<Vec<StartFault>, Error> {
    let data = &long.snapshot;
    let (start, end) = (data.snapshot_date, data.calc_horizon_date);
    let mut faults = Vec::new();
    for source in &data.sources {
        if source.source_type != SourceType::Make
            || source.bom_revision_id.is_some()
            || !horizon::enters(source, start, end)
        {
            continue;
        }
        let revisions: Vec<String> = sqlx::query_scalar(
            "SELECT r.number FROM item_source s
             JOIN bom_revision r ON r.bom_id = s.bom_id AND r.site_location_id = s.site_location_id
              AND (s.bom_revision_id IS NULL OR r.id = s.bom_revision_id)
             WHERE s.id = $1::text::uuid ORDER BY r.number",
        )
        .bind(&source.id.0)
        .fetch_all(&mut *db)
        .await?;
        let known = if revisions.is_empty() {
            "It has none.".to_owned()
        } else {
            format!("Its revisions are {}.", revisions.join(", "))
        };
        let text = format!(
            "Item {} at site {} needs one active BOM revision that is valid from {start} to {end}. {known}",
            number(&names.items, &source.item_id),
            number(&names.sites, &source.site_location_id),
        );
        faults.push(StartFault::new("BOM revision", 1, text));
    }
    Ok(faults)
}

/// Finds revisions without an active operation.
async fn route_faults(
    db: &mut PgConnection,
    revisions: &[Uuid],
) -> Result<Option<StartFault>, Error> {
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT r.number FROM bom_revision r WHERE r.id = ANY($1) AND NOT EXISTS (
             SELECT FROM bom_operation o JOIN bom_operation_status s ON s.id = o.status_id
             WHERE o.bom_revision_id = r.id AND s.code = 'active')",
    )
    .bind(revisions)
    .fetch_all(db)
    .await?;
    let (count, text) = names(missing);
    Ok((count > 0).then(|| {
        let text = format!("{count} BOM revisions have no active operation: {text}.");
        StartFault::new("BOM revisions without an operation", count, text)
    }))
}

/// Finds work centers without an active station.
///
/// An operation with its own resource requirement does not use the stations
/// of its work center.
async fn missing_stations(
    db: &mut PgConnection,
    revisions: &[Uuid],
) -> Result<Option<StartFault>, Error> {
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH station AS ({STATIONS})
         SELECT c.number, min(o.number) FROM bom_operation o
         JOIN bom_operation_status s ON s.id = o.status_id
         JOIN work_center c ON c.id = o.work_center_id
         WHERE o.bom_revision_id = ANY($1) AND s.code = 'active'
           AND NOT EXISTS (SELECT FROM station WHERE work_center_id = c.id)
           AND NOT EXISTS (SELECT FROM sched_bom_operation_resource_req
                           WHERE bom_operation_id = o.id)
         GROUP BY c.id, c.number"
    )))
    .bind(revisions)
    .fetch_all(db)
    .await?;
    Ok(station_fault(rows))
}

/// Finds work centers whose stations have no open time in the whole schedule.
async fn closed_stations(
    db: &mut PgConnection,
    schedule: &StaticSchedule,
) -> Result<Option<StartFault>, Error> {
    let open: BTreeSet<_> = schedule
        .calendars
        .iter()
        .filter(|row| !row.intervals.is_empty())
        .map(|row| &row.calendar_id)
        .collect();
    let open: BTreeSet<_> = schedule
        .resources
        .iter()
        .filter(|row| open.contains(&row.calendar_id))
        .map(|row| &row.id)
        .collect();
    let groups: BTreeSet<_> = schedule
        .resource_groups
        .iter()
        .filter(|row| row.member_resource_ids.iter().any(|id| open.contains(id)))
        .map(|row| &row.id)
        .collect();
    let closed = schedule.operations.values().flatten().filter(|step| {
        !step.requirements.iter().any(|row| {
            row.is_primary
                && match &row.selector {
                    ResourceSelector::Specific(id) => open.contains(id),
                    ResourceSelector::Group { group_id, .. } => groups.contains(group_id),
                }
        })
    });
    let closed: Vec<_> = closed
        .filter_map(|step| Uuid::try_parse(&step.op_id.0).ok())
        .collect();
    let rows = sqlx::query_as(
        "SELECT c.number, min(o.number) FROM bom_operation o
         JOIN work_center c ON c.id = o.work_center_id
         WHERE o.id = ANY($1) GROUP BY c.id, c.number",
    )
    .bind(closed)
    .fetch_all(db)
    .await?;
    Ok(station_fault(rows))
}

/// Names each work center with one of its operations.
fn station_fault(rows: Vec<(String, String)>) -> Option<StartFault> {
    let rows = rows.into_iter();
    let (count, text) = names(rows.map(|(center, step)| format!("{center} (operation {step})")));
    (count > 0).then(|| {
        let text = format!(
            "{count} work centers have no active station with open time: {text}. Nothing can be made there."
        );
        StartFault::new("work centers without an open station", count, text)
    })
}

// ---- Parts of the factory ----

/// Revisions from which a lot can be made. Phantoms need no route.
fn made_revisions(longs: &[Long]) -> Vec<Uuid> {
    let mut revisions = BTreeSet::new();
    for long in longs {
        let policies = long.snapshot.policies.iter();
        let phantoms: BTreeSet<_> = policies
            .filter(|policy| policy.phantom)
            .map(|policy| (&policy.item_id, &policy.site_location_id))
            .collect();
        for source in &long.snapshot.sources {
            if !phantoms.contains(&(&source.item_id, &source.site_location_id)) {
                let id = source.bom_revision_id.as_ref();
                revisions.extend(id.and_then(|id| Uuid::try_parse(&id.0).ok()));
            }
        }
    }
    revisions.into_iter().collect()
}

/// Days after the run in which a transfer can arrive and leave processing.
fn margin_days(snapshot: &PlanningSnapshot) -> u32 {
    let transit = snapshot
        .sources
        .iter()
        .filter(|source| source.source_type == SourceType::Transfer)
        .map(|source| source.lead_time_days);
    let processing = snapshot.policies.iter().map(|p| p.gr_processing_days);
    // One working day in each week, and a year of closed days.
    let processing = processing.max().unwrap_or(0).saturating_mul(7);
    transit
        .max()
        .unwrap_or(0)
        .saturating_add(processing)
        .saturating_add(CLOSED_DAYS)
        .min(MAX_MARGIN_DAYS)
}

async fn clock(
    db: &mut PgConnection,
    timezone: &str,
    start_date: NaiveDate,
    start_at: DateTime<Utc>,
    schedule: &StaticSchedule,
) -> Result<SimClock, Error> {
    // The first midnight of a date that has two, as in the capacity of MRP.
    let first: Vec<i64> = sqlx::query_scalar(
        "SELECT extract(epoch FROM least(d AT TIME ZONE $2::text,
                    ((d - interval '1 microsecond') AT TIME ZONE $2) + interval '1 microsecond')
                    - $3::timestamptz)::bigint
         FROM generate_series($1::date::timestamp, $1::date::timestamp + ($4 - 1) * interval '1 day',
                              interval '1 day') d
         ORDER BY d",
    )
    .bind(start_date)
    .bind(timezone)
    .bind(start_at)
    .bind(i32::try_from(schedule.local_days.len()).unwrap_or(i32::MAX))
    .fetch_all(db)
    .await?;
    let days = schedule.local_days.iter().zip(first);
    let days = days.map(|(local, first)| ClockDay {
        first_midnight_at: SchedTime(first),
        local: *local,
    });
    let cutoffs = schedule.receiving_cutoffs.iter();
    let cutoffs = cutoffs.map(|(site, list)| (ExtKey(site.0.clone()), list.clone()));
    Ok(SimClock::new(
        start_date,
        days.collect(),
        cutoffs.collect(),
    )?)
}

/// Open time of each station for each work center that uses it.
async fn stations(
    db: &mut PgConnection,
    schedule: &StaticSchedule,
) -> Result<Vec<StationCalendar>, Error> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{STATIONS} ORDER BY w.id, r.id"
    )))
    .fetch_all(db)
    .await?;
    let calendars: BTreeMap<_, _> = schedule
        .calendars
        .iter()
        .map(|row| (&row.calendar_id, &row.intervals))
        .collect();
    let resources: BTreeMap<_, _> = schedule
        .resources
        .iter()
        .map(|row| (row.id.0.as_str(), row))
        .collect();
    let mut stations = Vec::with_capacity(rows.len());
    for (center, resource) in rows {
        let resource = resource.to_string();
        if let Some(row) = resources.get(resource.as_str())
            && let Some(open) = calendars.get(&row.calendar_id)
        {
            stations.push(StationCalendar {
                station: row.id.clone(),
                work_center_id: ExtKey(center.to_string()),
                open: (*open).clone(),
            });
        }
    }
    Ok(stations)
}

async fn sales_details(db: &mut PgConnection) -> Result<SalesDetails, Error> {
    let releases: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT id, sales_order_line_id FROM sales_order_line_release")
            .fetch_all(&mut *db)
            .await?;
    let undated: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM sales_order_line l
         JOIN sales_order h ON h.id = l.sales_order_id
         JOIN sales_order_status hs ON hs.id = h.status_id
         JOIN sales_order_line_status ls ON ls.id = l.status_id
         WHERE hs.open AND ls.open AND coalesce(l.promised_at, l.requested_at) IS NULL",
    )
    .fetch_all(db)
    .await?;
    let key = |id: Uuid| ExtKey(id.to_string());
    Ok(SalesDetails {
        release_lines: releases
            .into_iter()
            .map(|(release, line)| (key(release), key(line)))
            .collect(),
        undated: undated
            .into_iter()
            .map(|id| DemandRef::SalesOrderLine(key(id)))
            .collect(),
    })
}

async fn pools(db: &mut PgConnection) -> Result<BTreeMap<ExtKey, String>, Error> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as("SELECT id, number FROM demand_pool")
        .fetch_all(db)
        .await?;
    let rows = rows.into_iter();
    Ok(rows
        .map(|(id, number)| (ExtKey(id.to_string()), number))
        .collect())
}

/// Finds the operation of every BOM line of the snapshots.
async fn route_lines(
    db: &mut PgConnection,
    longs: &[Long],
    schedule: &StaticSchedule,
) -> Result<std::collections::HashMap<ExtKey, RouteLine>, Error> {
    let boms = longs.iter().flat_map(|long| &long.snapshot.boms);
    let revisions: BTreeSet<_> = boms
        .filter_map(|bom| Uuid::try_parse(&bom.id.0).ok())
        .collect();
    let revisions: Vec<_> = revisions.into_iter().collect();
    let rows: Vec<(Uuid, String, Uuid, Uuid)> = sqlx::query_as(
        "SELECT l.id, l.number, o.id, o.bom_revision_id
         FROM bom_operation_line l JOIN bom_operation o ON o.id = l.bom_operation_id
         WHERE o.bom_revision_id = ANY($1)",
    )
    .bind(&revisions)
    .fetch_all(db)
    .await?;
    let mut places = BTreeMap::new();
    for route in schedule.operations.values() {
        for (index, step) in route.iter().enumerate() {
            places.insert(step.op_id.0.as_str(), index);
        }
    }
    let rows = rows.into_iter().map(|(line, number, operation, revision)| {
        let row = RouteLine {
            bom_revision_id: ExtKey(revision.to_string()),
            // A phantom has no route here. Its parts go to the first operation.
            operation: places
                .get(operation.to_string().as_str())
                .copied()
                .unwrap_or(0),
            durable_key: number.into(),
        };
        (ExtKey(line.to_string()), row)
    });
    Ok(rows.collect())
}
