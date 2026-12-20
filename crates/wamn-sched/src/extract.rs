//! Read one consistent scheduling snapshot from the operational catalog.

mod advisory;
mod calendars;
mod frozen;
mod material;
mod operations;
mod resources;
mod running;
mod sites;
pub(crate) mod work_orders;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sched_core::{
    CapacityMode, Direction, MaterialConstraintMode, OpKey, OrderRef, PriorityPolicy, SchedOrder,
    SchedTime, ScheduleConfig, SchedulingSnapshot,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    Error,
    convert::{Clock, uuid},
    error,
};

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
    /// Selection rule for ready operations.
    pub priority_policy: PriorityPolicy,
    /// Fail the run on the first order error.
    pub fail_fast: bool,
    /// Freeze matching operations inside the site time fence.
    pub respect_frozen_time_fence: bool,
    /// Source of advisory orders and material pegs, if any.
    pub mrp_run_id: Option<Uuid>,
}

/// Work order values used to detect changes before applying a schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkOrderInput {
    /// Work order header.
    pub work_order_id: Uuid,
    /// Header status at extraction.
    pub status_id: i32,
    /// Ordered quantity in the work order unit.
    pub quantity: Decimal,
    /// Quantity already built in the same unit.
    pub built_quantity: Decimal,
    /// Digest of the operation inputs.
    pub ops_hash: String,
    /// Number of executions at extraction.
    pub exec_count: i32,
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
    /// Baselines for scheduled and ejected work orders.
    pub work_order_inputs: Vec<WorkOrderInput>,
    /// Recoverable discrepancies encountered during extraction.
    pub warnings: Vec<String>,
}

/// Order header and open steps to record without scheduling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectedOrder {
    /// Header without the invalid routing.
    pub order: SchedOrder,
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
    /// Faults followed by any running resource notice.
    pub messages: Vec<InvalidDataMessage>,
}

/// A fault or running resource notice for an ejected order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidDataMessage {
    /// Description using stable catalog names.
    pub reason: String,
    /// Resource used by a running operation, when known.
    pub resource_id: Option<Uuid>,
}

#[derive(Default)]
struct Faults {
    fail_fast: bool,
    line_number: i32,
    messages: BTreeMap<i32, Vec<InvalidDataMessage>>,
}

impl Faults {
    fn report(&mut self, error: Error, reason: String) -> Result<(), Error> {
        if self.fail_fast {
            return Err(error);
        }
        self.messages
            .entry(self.line_number)
            .or_default()
            .push(InvalidDataMessage {
                reason,
                resource_id: None,
            });
        Ok(())
    }
}

/// Execution selected for a running work order operation (S21).
struct RunningOperation {
    started_at: DateTime<Utc>,
    setup_at: Option<DateTime<Utc>>,
    candidates: Vec<Uuid>,
}

/// For a work order, op_id is the work order operation UUID (S4).
/// For an advisory order it is the BOM operation UUID (S20).
struct Orders {
    fail_fast: bool,
    rows: Vec<SchedOrder>,
    /// Membership by work order operation UUID means the operation is running.
    running: BTreeMap<Uuid, RunningOperation>,
}

impl Orders {
    fn push(
        &mut self,
        mut order: SchedOrder,
        mut faults: Faults,
        data: &mut Extracted,
    ) -> Result<(), Error> {
        if faults.messages.is_empty() {
            self.rows.push(order);
            return Ok(());
        }
        let mut operations = Vec::with_capacity(order.operations.len());
        for op in order.operations.drain(..) {
            let op_id = uuid(&op.op_id)?;
            let mut messages = faults.messages.remove(&op.line_number).unwrap_or_default();
            if matches!(order.order_ref, OrderRef::WorkOrder(_))
                && let Some(exec) = self.running.get(&op_id)
            {
                messages.push(running::notice(&data.snapshot, exec, &op)?);
            }
            operations.push(EjectedOperation {
                op_id,
                line_number: op.line_number,
                messages,
            });
        }
        data.ejected_orders.push(EjectedOrder { order, operations });
        Ok(())
    }
}

/// Reads scheduling inputs in one read-only, repeatable-read transaction.
///
/// # Errors
///
/// Returns an error for database failures, an invalid timezone or an empty
/// or unrepresentable scheduling horizon.
pub async fn extract(pool: &PgPool, options: &ExtractOptions) -> Result<Extracted, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let planning_timezone: String = sqlx::query_scalar(
        "SELECT planning_timezone FROM mrp_planning_control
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

    let mut orders = Orders {
        fail_fast: options.fail_fast,
        rows: Vec::new(),
        running: running::load(&mut tx, clock.snapshot_at).await?,
    };
    let start = orders
        .running
        .values()
        .fold(clock.snapshot_at, |start, op| start.min(op.started_at));
    let snapshot = SchedulingSnapshot {
        config: ScheduleConfig {
            capacity_mode: options.capacity_mode,
            direction: options.direction,
            material_mode: options.material_mode,
            priority_policy: options.priority_policy,
            horizon_end_at,
        },
        calendars: calendars::load(
            &mut tx,
            clock,
            &planning_timezone,
            start,
            utc_horizon_end_at,
        )
        .await?,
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
    };
    let mut data = Extracted {
        snapshot,
        planning_timezone,
        ejected_orders: Vec::new(),
        ejected_supplies: BTreeMap::new(),
        work_order_inputs: Vec::new(),
        warnings: Vec::new(),
    };
    let centers = resources::load(&mut tx, clock, &mut data.snapshot).await?;
    let routes = operations::load(&mut tx, centers).await?;
    work_orders::load(&mut tx, clock, &routes, &mut orders, &mut data).await?;
    if let Some(run) = options.mrp_run_id {
        advisory::load(&mut tx, clock, run, &routes, &mut orders, &mut data).await?;
    }
    data.ejected_orders
        .sort_by(|a, b| a.order.durable_key.cmp(&b.order.durable_key));
    running::lock(clock, &mut orders, &mut data)?;
    frozen::lock(
        &mut tx,
        clock,
        options.respect_frozen_time_fence,
        &mut orders,
        &mut data,
    )
    .await?;
    calendars::clip(&mut data.snapshot.calendars, horizon_end_at);
    if let Some(run) = options.mrp_run_id {
        material::load(&mut tx, clock, run, &mut orders, &mut data).await?;
    }
    data.snapshot.orders = orders.rows;
    tx.commit().await?;
    Ok(data)
}
