//! Scheduling results and work order baselines written at completion.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sched_core::{LoadTarget, OperationScheduleStatus, OrderRef, SchedulingResult};
use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::control::RunHandle;
use crate::convert::{Clock, Code, uuid};
use crate::{Error, WorkOrderInput, error};

/// Rows written in one committed persistence transaction.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PersistSummary {
    /// Operation schedules.
    pub operations: u64,
    /// Resource booking segments.
    pub bookings: u64,
    /// Capacity load rows.
    pub load_rows: u64,
    /// Scheduling exceptions.
    pub exceptions: u64,
    /// Captured work order inputs.
    pub work_orders: u64,
}

// Transpose whole rows so UNNEST never pads a shorter array with NULLs.
macro_rules! ledger {
    ($row:ident, $table:literal, { $($column:ident: $ty:ty),+ $(,)? }) => {
        struct $row {
            $($column: $ty),+
        }

        impl $row {
            async fn insert(db: &mut PgConnection, rows: Vec<Self>) -> Result<u64, Error> {
                if rows.is_empty() {
                    return Ok(0);
                }
                let count = rows.len();
                $(let mut $column = Vec::with_capacity(count);)+
                for row in rows {
                    $($column.push(row.$column);)+
                }
                let mut sql = QueryBuilder::<Postgres>::new(concat!(
                    "INSERT INTO ", $table, " (", stringify!($($column),+), ") SELECT ",
                    stringify!($($column),+), " FROM UNNEST("
                ));
                let mut args = sql.separated(", ");
                $(args.push_bind($column);)+
                sql.push(concat!(") WITH ORDINALITY AS input(",
                    stringify!($($column),+), ") ORDER BY ordinality"));
                let written = sql.build().execute(db).await?.rows_affected();
                if usize::try_from(written) != Ok(count) {
                    return Err(error::invalid_result(concat!("incomplete insert into ", $table)));
                }
                Ok(written)
            }
        }
    };
}

ledger!(Baseline, "sched_run_work_order_input", {
    sched_run_id: Uuid,
    work_order_id: Uuid,
    captured_status_id: i32,
    captured_quantity: Decimal,
    captured_built_quantity: Decimal,
    captured_ops_hash: String,
    captured_exec_count: i32,
});

ledger!(Operation, "sched_operation_schedule", {
    id: Uuid,
    sched_run_id: Uuid,
    order_type: &'static str,
    order_id: Uuid,
    operation_id: Uuid,
    scheduled_start_at: Option<DateTime<Utc>>,
    scheduled_end_at: Option<DateTime<Utc>>,
    setup_seconds: i32,
    run_seconds: i32,
    tardiness_seconds: i64,
    status: &'static str,
    blocking_reason: Option<&'static str>,
});

ledger!(Booking, "sched_resource_booking", {
    id: Uuid,
    sched_run_id: Uuid,
    operation_schedule_id: Uuid,
    req_line_number: i32,
    resource_id: Option<Uuid>,
    group_id: Option<Uuid>,
    phase: &'static str,
    quantity: i32,
    segment_start_at: DateTime<Utc>,
    segment_end_at: DateTime<Utc>,
});

ledger!(Load, "sched_capacity_load", {
    id: Uuid,
    sched_run_id: Uuid,
    resource_id: Option<Uuid>,
    group_id: Option<Uuid>,
    bucket_start_at: DateTime<Utc>,
    bucket_end_at: DateTime<Utc>,
    capacity_seconds: i64,
    load_seconds: i64,
});

ledger!(Capability, "sched_capacity_load_capability", {
    capacity_load_id: Uuid,
    capability_id: Uuid,
});

ledger!(Exception, "sched_exception", {
    id: Uuid,
    sched_run_id: Uuid,
    order_type: Option<&'static str>,
    order_id: Option<Uuid>,
    operation_id: Option<Uuid>,
    resource_id: Option<Uuid>,
    group_id: Option<Uuid>,
    exception_type: &'static str,
    reason: String,
    timestamp_at: Option<DateTime<Utc>>,
});

fn order_id(order: &OrderRef) -> Result<Uuid, Error> {
    match order {
        OrderRef::WorkOrder(key)
        | OrderRef::Commitment(key)
        | OrderRef::PlannedOrder(key)
        | OrderRef::WhatIf(key) => uuid(key),
    }
}

fn target_ids(target: &LoadTarget) -> Result<(Option<Uuid>, Option<Uuid>), Error> {
    match target {
        LoadTarget::Resource(key) => Ok((Some(uuid(key)?), None)),
        LoadTarget::Pool { group_id, .. } => Ok((None, Some(uuid(group_id)?))),
    }
}

fn quantity(column: &str, value: Decimal) -> Result<Decimal, Error> {
    // PostgreSQL silently rounds excess fractional digits on assignment.
    if value.normalize().scale() > 6 || value.abs() >= Decimal::from(1_000_000_000_000_i64) {
        return Err(error::invalid_result(format!(
            "work order {column} value {value} does not fit numeric(18, 6) exactly"
        )));
    }
    Ok(value)
}

fn integer<T: TryFrom<u64>>(column: &str, value: u64) -> Result<T, Error> {
    T::try_from(value)
        .map_err(|_| error::invalid_result(format!("{column} value {value} exceeds integer range")))
}

pub(crate) async fn persist(
    db: &mut PgConnection,
    run: &RunHandle,
    inputs: &[WorkOrderInput],
    result: &SchedulingResult,
) -> Result<PersistSummary, Error> {
    let sched_run_id = run.run_id();
    let clock = Clock::new(run.options().extract.as_of_at);
    let mut baselines = Vec::with_capacity(inputs.len());
    for r in inputs {
        baselines.push(Baseline {
            sched_run_id,
            work_order_id: r.work_order_id,
            captured_status_id: r.status_id,
            captured_quantity: quantity("captured_quantity", r.quantity)?,
            captured_built_quantity: quantity("captured_built_quantity", r.built_quantity)?,
            captured_ops_hash: r.ops_hash.clone(),
            captured_exec_count: r.exec_count,
        });
    }
    let work_orders = Baseline::insert(db, baselines).await?;

    let mut ids = BTreeMap::new();
    let mut operations = Vec::with_capacity(result.operations.len());
    for r in &result.operations {
        let id = Uuid::now_v7();
        if ids.insert(&r.op_key, id).is_some() {
            return Err(error::invalid_result(format!(
                "duplicate operation {:?}",
                r.op_key
            )));
        }
        let (scheduled_start_at, scheduled_end_at) =
            if r.status == OperationScheduleStatus::Unscheduled {
                (None, None)
            } else {
                (
                    r.scheduled_start_s.map(|s| clock.to_utc(s)).transpose()?,
                    r.scheduled_end_s.map(|s| clock.to_utc(s)).transpose()?,
                )
            };
        operations.push(Operation {
            id,
            sched_run_id,
            order_type: r.op_key.order_ref.code(),
            order_id: order_id(&r.op_key.order_ref)?,
            operation_id: uuid(&r.op_key.op_id)?,
            scheduled_start_at,
            scheduled_end_at,
            setup_seconds: integer("operation setup_seconds", r.setup_seconds)?,
            run_seconds: integer("operation run_seconds", r.run_seconds)?,
            tardiness_seconds: integer("operation tardiness_seconds", r.tardiness_seconds)?,
            status: r.status.code(),
            blocking_reason: r.blocking_reason.as_ref().map(Code::code),
        });
    }
    let operations = Operation::insert(db, operations).await?;

    let mut bookings = Vec::with_capacity(result.bookings.len());
    for r in &result.bookings {
        let (resource_id, group_id) = target_ids(&r.target)?;
        let operation_schedule_id = ids.get(&r.op_key).copied().ok_or_else(|| {
            error::invalid_result(format!(
                "booking refers to unknown operation {:?}",
                r.op_key
            ))
        })?;
        bookings.push(Booking {
            id: Uuid::now_v7(),
            sched_run_id,
            operation_schedule_id,
            req_line_number: r.req_line_number,
            resource_id,
            group_id,
            phase: r.phase.code(),
            quantity: integer("booking quantity", u64::from(r.quantity))?,
            segment_start_at: clock.to_utc(r.start_s)?,
            segment_end_at: clock.to_utc(r.end_s)?,
        });
    }
    let bookings = Booking::insert(db, bookings).await?;

    let mut loads = Vec::with_capacity(result.load_buckets.len());
    let mut capabilities = Vec::new();
    for r in &result.load_buckets {
        let id = Uuid::now_v7();
        let (resource_id, group_id) = target_ids(&r.target)?;
        if let LoadTarget::Pool {
            required_capabilities,
            ..
        } = &r.target
        {
            for key in required_capabilities {
                capabilities.push(Capability {
                    capacity_load_id: id,
                    capability_id: uuid(key)?,
                });
            }
        }
        loads.push(Load {
            id,
            sched_run_id,
            resource_id,
            group_id,
            bucket_start_at: clock.to_utc(r.bucket_start_s)?,
            bucket_end_at: clock.to_utc(r.bucket_end_s)?,
            capacity_seconds: integer("capacity load capacity_seconds", r.capacity_seconds)?,
            load_seconds: integer("capacity load load_seconds", r.load_seconds)?,
        });
    }
    let load_rows = Load::insert(db, loads).await?;
    Capability::insert(db, capabilities).await?;

    let mut exceptions = Vec::with_capacity(result.exceptions.len());
    for r in &result.exceptions {
        let order = r
            .op_key
            .as_ref()
            .map(|op| &op.order_ref)
            .or(r.order_ref.as_ref());
        let (resource_id, group_id) = match &r.target {
            Some(target) => target_ids(target)?,
            None => (None, None),
        };
        exceptions.push(Exception {
            id: Uuid::now_v7(),
            sched_run_id,
            order_type: order.map(Code::code),
            order_id: order.map(order_id).transpose()?,
            operation_id: r.op_key.as_ref().map(|op| uuid(&op.op_id)).transpose()?,
            resource_id,
            group_id,
            exception_type: r.exception_type.code(),
            reason: r.reason.clone(),
            timestamp_at: r.timestamp_s.map(|s| clock.to_utc(s)).transpose()?,
        });
    }
    let exceptions = Exception::insert(db, exceptions).await?;
    Ok(PersistSummary {
        operations,
        bookings,
        load_rows,
        exceptions,
        work_orders,
    })
}
