//! Read one consistent scheduling snapshot from the operational catalog.

mod advisory;
mod calendars;
mod catalog;
pub use catalog::{CatalogFault, catalog_faults};
mod material;
mod operations;
mod resources;
mod sites;
mod work_orders;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use sched_core::{
    CapacityMode, Direction, MaterialConstraintMode, OpKey, PriorityPolicy, SchedOrder, SchedTime,
    ScheduleConfig, SchedulingSnapshot,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    Error, RunType, control,
    convert::{Clock, uuid},
    error,
};

/// Selects which parts must be ready when a job starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum MaterialScope {
    /// Each operation waits for its own parts.
    #[default]
    Operation,
    /// The first operation of an unstarted job waits for all parts.
    Order,
}

impl MaterialScope {
    /// Checks the scope before selecting an MRP run.
    ///
    /// # Errors
    ///
    /// Order scope requires material checks.
    pub fn validate(self, mode: MaterialConstraintMode) -> Result<(), Error> {
        if self == Self::Order && mode == MaterialConstraintMode::Off {
            return Err(error::invalid_material_scope());
        }
        Ok(())
    }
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
    /// Calendar days before the MRP release date. Use -1 to remove the limit.
    pub max_days_early: i32,
    /// Selection rule for ready operations.
    pub priority_policy: PriorityPolicy,
    /// Fail the run on the first order error.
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
    /// Durable keys of ejected supplies for each waiting operation.
    pub ejected_supplies: BTreeMap<OpKey, BTreeSet<String>>,
    pub(crate) unavailable_parts: BTreeMap<OpKey, BTreeSet<String>>,
    pub(crate) lots: BTreeMap<OpKey, BTreeSet<Lot>>,
    /// Recoverable discrepancies encountered during extraction.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Lot {
    pub id: String,
    pub item: String,
    // PostgreSQL text preserves negative infinity, which chrono cannot represent.
    pub expiration_at: String,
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
    options.material_scope.validate(options.material_mode)?;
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
    // Admission committed before this snapshot, so another MRP run may have published.
    if run_type == RunType::Authoritative
        && let Some(id) = options.mrp_run_id
    {
        control::check_mrp_run(&mut tx, id, run_type).await?;
    }
    let planning_timezone: String = sqlx::query_scalar(
        "SELECT timezone FROM system_setting
         WHERE singleton_key ORDER BY singleton_key",
    )
    .fetch_one(&mut *tx)
    .await?;

    let clock = Clock::new(options.snapshot_at);
    let horizon_end_at = clock.to_sched(options.horizon_end_at)?;
    if horizon_end_at <= SchedTime(0) {
        return Err(error::horizon());
    }
    let utc_horizon_end_at = clock.to_utc(horizon_end_at)?;
    sqlx::query("SELECT $1::timestamptz AT TIME ZONE $2::text")
        .bind(clock.snapshot_at)
        .bind(&planning_timezone)
        .execute(&mut *tx)
        .await
        .map_err(
            |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
                Some("22023") => error::timezone(&planning_timezone),
                _ => Error::from(e),
            },
        )?;

    let snapshot = SchedulingSnapshot {
        config: ScheduleConfig {
            capacity_mode: options.capacity_mode,
            direction: options.direction,
            material_mode: options.material_mode,
            priority_policy: options.priority_policy,
            horizon_end_at,
        },
        calendars: calendars::load(&mut tx, clock, &planning_timezone, utc_horizon_end_at).await?,
        site_day_tables: sites::day_tables(&mut tx, clock, &planning_timezone, utc_horizon_end_at)
            .await?,
        load_buckets: sites::load_buckets(&mut tx, clock, &planning_timezone, utc_horizon_end_at)
            .await?,
        capabilities: Vec::new(),
        resources: Vec::new(),
        resource_groups: Vec::new(),
        capability_windows: Vec::new(),
        setup_matrix: Vec::new(),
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
        ejected_supplies: BTreeMap::new(),
        unavailable_parts: BTreeMap::new(),
        lots: BTreeMap::new(),
        warnings: Vec::new(),
    };
    let centers = resources::load(&mut tx, clock, &mut data.snapshot, None).await?;
    let routes = operations::load(&mut tx, centers, &data.snapshot).await?;
    work_orders::load(&mut tx, clock, &routes, options.fail_fast, &mut data).await?;
    if let Some(run) = options.mrp_run_id {
        advisory::load(&mut tx, clock, run, &routes, options, &mut data).await?;
        material::load(&mut tx, clock, run, options.material_scope, &mut data).await?;
    } else if options.material_mode == MaterialConstraintMode::On {
        data.warnings
            .push("Material was not checked, because the run has no MRP run.".into());
    }
    data.ejected_orders
        .sort_by(|a, b| a.order.durable_key.cmp(&b.order.durable_key));
    tx.commit().await?;
    Ok(data)
}
