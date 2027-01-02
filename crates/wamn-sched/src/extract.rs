//! Read one consistent scheduling snapshot from the operational catalog.

mod advisory;
mod calendars;
mod catalog;
mod cycles;
pub use catalog::{CatalogFault, catalog_faults};
pub(crate) use sales::SaleLine;
mod material;
mod operations;
mod resources;
mod sales;
mod sites;
mod transfers;
mod work_orders;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
pub use sched_core::material::MaterialScope;
use sched_core::{
    CapacityMode, Direction, EdgeLag, ExtKey, MaterialConstraintMode, NodeKey, OpKey,
    PriorityPolicy, SchedOrder, SchedTime, SchedTransfer, ScheduleConfig, SchedulingSnapshot,
    SiteWorkingDay, StaticSchedule, TransferRef,
    material::{LotUse, PartDates},
};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    Error, RunType, control,
    convert::{Clock, uuid},
    error,
};

/// Checks the material scope before the caller selects an MRP run.
///
/// # Errors
///
/// Order scope requires material checks.
pub fn validate_material_scope(
    scope: MaterialScope,
    mode: MaterialConstraintMode,
) -> Result<(), Error> {
    if scope == MaterialScope::Order && mode == MaterialConstraintMode::Off {
        return Err(error::invalid_material_scope());
    }
    Ok(())
}

/// Parameters shared by every loader in one extraction.
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    /// Start of the schedule, cut to whole seconds.
    pub snapshot_at: DateTime<Utc>,
    /// Exclusive end of the schedule, cut to whole seconds.
    pub horizon_end_at: DateTime<Utc>,
    /// Whether operations compete for capacity.
    pub capacity_mode: CapacityMode,
    /// Direction of placement.
    pub direction: Direction,
    /// Whether external material availability constrains placement.
    pub material_mode: MaterialConstraintMode,
    /// Parts that constrain the first operation.
    pub material_scope: MaterialScope,
    /// Override the system rule for supply assignments.
    pub supply_links: Option<sched_core::shared::SupplyLinks>,
    /// Calendar days before the MRP release date. Use -1 to remove the limit.
    pub max_days_early: i32,
    /// Selection rule for ready operations.
    pub priority_policy: PriorityPolicy,
    /// Fail the run on the first error in an order or a transfer.
    pub fail_fast: bool,
    /// Source of advisory orders and material pegs, if any.
    pub mrp_run_id: Option<Uuid>,
}

/// Checks the release date limit before the caller selects an MRP run.
///
/// # Errors
///
/// Rejects values below -1 and early starts without material checks.
pub fn validate_max_days_early(
    days: i32,
    material_mode: MaterialConstraintMode,
) -> Result<(), Error> {
    if days < -1 {
        return Err(error::invalid_max_days_early("must be at least -1."));
    }
    if days != 0 && material_mode == MaterialConstraintMode::Off {
        return Err(error::invalid_max_days_early(
            "must be 0 when material_mode is off.",
        ));
    }
    Ok(())
}

/// Scheduling inputs and publication metadata captured together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    /// Normalized inputs for the scheduling engine.
    pub snapshot: SchedulingSnapshot,
    /// Planning timezone used for local times and dates.
    pub planning_timezone: String,
    /// Orders excluded from scheduling because their inputs were invalid.
    pub ejected_orders: Vec<EjectedOrder>,
    /// Transfers excluded from scheduling because their inputs were invalid.
    pub ejected_transfers: Vec<EjectedTransfer>,
    /// Durable keys of ejected supplies for each waiting operation or transfer.
    pub ejected_supplies: BTreeMap<NodeKey, BTreeSet<String>>,
    pub(crate) unavailable_parts: BTreeMap<NodeKey, BTreeSet<String>>,
    /// Parts of each operation and transfer for the explanation.
    pub(crate) parts: BTreeMap<NodeKey, PartDates>,
    /// Sales lines with production or transfers, only for a finite schedule.
    pub(crate) sales: Vec<SaleLine>,
    pub(crate) lots: BTreeMap<OpKey, BTreeSet<LotUse>>,
    pub(crate) receipts: BTreeMap<TransferRef, Receipt>,
    /// Working days of each destination, also after the horizon.
    pub(crate) receiving_days: BTreeMap<ExtKey, Vec<SiteWorkingDay>>,
    /// Recoverable discrepancies encountered during extraction.
    pub warnings: Vec<String>,
}

/// Use of a transfer at its destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Receipt {
    /// Goods processing after the arrival.
    pub lag: EdgeLag,
    /// Operations that use the goods.
    pub users: BTreeSet<OpKey>,
}

/// A transfer to record without scheduling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectedTransfer {
    /// The transfer with zero or the horizon in place of an invalid value.
    pub transfer: SchedTransfer,
    /// Faults that name the transfer by its durable key.
    pub messages: Vec<String>,
}

impl EjectedTransfer {
    fn new(transfer: SchedTransfer, faults: &[String]) -> Self {
        let name = &transfer.durable_key;
        Self {
            messages: faults
                .iter()
                .map(|fault| format!("Transfer {name}: {fault}"))
                .collect(),
            transfer,
        }
    }
}

/// Order header and open steps to record without scheduling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectedOrder {
    /// Header without the invalid routing.
    pub order: SchedOrder,
    /// Faults in the order header.
    pub messages: Vec<String>,
    /// Open steps in line number order.
    pub operations: Vec<EjectedOperation>,
}

/// An unscheduled work order or BOM operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectedOperation {
    /// Source operation.
    pub op_id: Uuid,
    /// Position in the route.
    pub line_number: i32,
    /// Faults described using stable catalog names.
    pub messages: Vec<String>,
}

#[derive(Default)]
struct Faults {
    fail_fast: bool,
    header: Vec<String>,
    line_number: i32,
    messages: BTreeMap<i32, Vec<String>>,
}

impl Faults {
    fn report_header(&mut self, error: Error, reason: String) -> Result<(), Error> {
        if self.fail_fast {
            return Err(error);
        }
        self.header.push(reason);
        Ok(())
    }

    fn report(&mut self, error: Error, reason: String) -> Result<(), Error> {
        if self.fail_fast {
            return Err(error);
        }
        self.messages
            .entry(self.line_number)
            .or_default()
            .push(reason);
        Ok(())
    }
}

impl Extracted {
    fn push(&mut self, mut order: SchedOrder, mut faults: Faults) -> Result<(), Error> {
        if faults.header.is_empty() && faults.messages.is_empty() {
            self.snapshot.orders.push(order);
            return Ok(());
        }
        let mut operations = Vec::with_capacity(order.operations.len());
        for op in order.operations.drain(..) {
            operations.push(EjectedOperation {
                op_id: uuid(&op.op_id)?,
                line_number: op.line_number,
                messages: faults.messages.remove(&op.line_number).unwrap_or_default(),
            });
        }
        self.ejected_orders.push(EjectedOrder {
            order,
            messages: faults.header,
            operations,
        });
        Ok(())
    }
}

/// Reads scheduling inputs in one read-only, repeatable-read transaction.
///
/// # Errors
///
/// Returns an error for database failures, invalid options or dates outside the supported range.
pub async fn extract(pool: &PgPool, options: &ExtractOptions) -> Result<Extracted, Error> {
    validate_material_scope(options.material_scope, options.material_mode)?;
    validate_max_days_early(options.max_days_early, options.material_mode)?;
    extract_for_run(pool, options, RunType::Simulation).await
}

pub(crate) async fn extract_for_run(
    pool: &PgPool,
    options: &ExtractOptions,
    run_type: RunType,
) -> Result<Extracted, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    // A deletion of the data waits for this lock. See wamn_mrp::extract::begin_read.
    sqlx::query("LOCK TABLE mrp_run IN ACCESS SHARE MODE")
        .execute(&mut *tx)
        .await?;
    // Admission committed before this snapshot, so another MRP run may have published.
    if run_type == RunType::Authoritative
        && let Some(id) = options.mrp_run_id
    {
        control::check_mrp_run(&mut tx, id, run_type).await?;
    }
    let clock = Clock::new(options.snapshot_at);
    let fixed = read_static(&mut tx, clock, options.horizon_end_at).await?;
    let StaticSchedule {
        calendars,
        site_day_tables,
        local_days,
        capabilities,
        resources,
        resource_groups,
        capability_windows,
        setup_matrix,
        ..
    } = fixed.schedule;
    let routes = fixed.routes;
    let planning_timezone = fixed.planning_timezone;
    let horizon_end_at = clock.to_utc(fixed.horizon_end_at)?;
    let snapshot = SchedulingSnapshot {
        pools: Vec::new(),
        config: ScheduleConfig {
            capacity_mode: options.capacity_mode,
            direction: options.direction,
            material_mode: options.material_mode,
            priority_policy: options.priority_policy,
            horizon_end_at: fixed.horizon_end_at,
        },
        calendars,
        site_day_tables,
        load_buckets: sites::load_buckets(&mut tx, clock, &planning_timezone, horizon_end_at)
            .await?,
        capabilities,
        resources,
        resource_groups,
        capability_windows,
        setup_matrix,
        initial_setup_families: BTreeMap::new(),
        orders: Vec::new(),
        precedence_edges: Vec::new(),
        transfers: Vec::new(),
        local_days: Vec::new(),
    };
    let mut data = Extracted {
        snapshot,
        planning_timezone,
        ejected_orders: Vec::new(),
        ejected_transfers: Vec::new(),
        ejected_supplies: BTreeMap::new(),
        unavailable_parts: BTreeMap::new(),
        parts: BTreeMap::new(),
        sales: Vec::new(),
        lots: BTreeMap::new(),
        receipts: BTreeMap::new(),
        receiving_days: BTreeMap::new(),
        warnings: Vec::new(),
    };
    let work = work_orders::load(&mut tx, clock, &routes, options.fail_fast, &mut data).await?;
    if let Some(run) = options.mrp_run_id {
        advisory::load(&mut tx, clock, run, &routes, options, &mut data).await?;
        transfers::load(&mut tx, clock, run, options.fail_fast, &mut data).await?;
        if !data.snapshot.transfers.is_empty() {
            data.snapshot.local_days = local_days;
        }
        material::load(&mut tx, clock, run, options, &mut data, &work).await?;
        receiving_days(&mut tx, clock, horizon_end_at, &mut data).await?;
    } else if options.material_mode == MaterialConstraintMode::On {
        data.warnings
            .push("Material was not checked, because the run has no MRP run.".into());
    }
    data.ejected_orders
        .sort_by(|a, b| a.order.durable_key.cmp(&b.order.durable_key));
    data.ejected_transfers
        .sort_by(|a, b| a.transfer.durable_key.cmp(&b.transfer.durable_key));
    tx.commit().await?;
    Ok(data)
}

/// Inputs of a run that do not depend on its plan.
struct StaticInputs {
    planning_timezone: String,
    horizon_end_at: SchedTime,
    /// Has no operation templates.
    schedule: StaticSchedule,
    routes: operations::Routes,
}

pub use calendars::stored_shifts;

/// Reads calendars, resources and operation templates through an open connection.
///
/// Time zero is `snapshot_at`, cut to whole seconds. The range ends at
/// `horizon_end_at`. The result has one route for each given BOM revision. For a
/// consistent result, open a `REPEATABLE READ` transaction first.
///
/// # Errors
///
/// Returns an error for database failures, an invalid range and any fault in a
/// resource. Fails on the first fault in a route, on a revision without active
/// operations and on an unknown revision.
pub async fn static_on(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
    horizon_end_at: DateTime<Utc>,
    revisions: &[Uuid],
) -> Result<StaticSchedule, Error> {
    let fixed = read_static(db, Clock::new(snapshot_at), horizon_end_at).await?;
    let mut schedule = fixed.schedule;
    schedule.operations = operations::templates(db, &fixed.routes, revisions).await?;
    Ok(schedule)
}

async fn read_static(
    db: &mut PgConnection,
    clock: Clock,
    horizon_end_at: DateTime<Utc>,
) -> Result<StaticInputs, Error> {
    let planning_timezone: String = sqlx::query_scalar(
        "SELECT timezone FROM system_setting
         WHERE singleton_key ORDER BY singleton_key",
    )
    .fetch_one(&mut *db)
    .await?;
    let horizon_end_at = clock.to_sched(horizon_end_at)?;
    if horizon_end_at <= SchedTime(0) {
        return Err(error::horizon());
    }
    let end = clock.to_utc(horizon_end_at)?;
    sqlx::query("SELECT $1::timestamptz AT TIME ZONE $2::text")
        .bind(clock.snapshot_at)
        .bind(&planning_timezone)
        .execute(&mut *db)
        .await
        .map_err(
            |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
                Some("22023") => error::timezone(&planning_timezone),
                _ => Error::from(e),
            },
        )?;

    let calendars = calendars::load(db, clock, &planning_timezone, end).await?;
    let (site_day_tables, receiving_cutoffs) =
        sites::day_tables(db, clock, &planning_timezone, end).await?;
    let mut schedule = StaticSchedule {
        calendars,
        site_day_tables,
        receiving_cutoffs,
        local_days: sites::local_days(db, clock, &planning_timezone, end).await?,
        ..StaticSchedule::default()
    };
    let centers = resources::load(db, clock, &mut schedule, None).await?;
    let routes = operations::load(db, centers, &schedule).await?;
    Ok(StaticInputs {
        planning_timezone,
        horizon_end_at,
        schedule,
        routes,
    })
}

/// Reads the days that goods processing needs after an arrival near the horizon.
///
/// These days stay outside the snapshot, because they cannot move any work.
async fn receiving_days(
    db: &mut PgConnection,
    clock: Clock,
    horizon_end_at: DateTime<Utc>,
    data: &mut Extracted,
) -> Result<(), Error> {
    let longest = data.receipts.values().map(|receipt| match receipt.lag {
        EdgeLag::WorkingDays { days, .. } => days,
        EdgeLag::WallSeconds(_) => 0,
    });
    let Some(longest) = longest.max() else {
        return Ok(());
    };
    // One working day in each week, plus a year of closed days, at most ten years.
    let days = longest.saturating_mul(7).saturating_add(366).min(3660);
    let end = horizon_end_at
        .checked_add_signed(TimeDelta::days(i64::from(days)))
        .unwrap_or(horizon_end_at);
    let destinations: BTreeSet<_> = data
        .snapshot
        .transfers
        .iter()
        .map(|t| &t.dst_site_location_id)
        .collect();
    let (tables, _) = sites::day_tables(db, clock, &data.planning_timezone, end).await?;
    data.receiving_days = tables
        .into_iter()
        .filter(|table| destinations.contains(&table.id))
        .map(|table| (table.id, table.working_days))
        .collect();
    Ok(())
}
