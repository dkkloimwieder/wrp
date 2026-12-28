//! Scheduling results written at completion.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sched_core::explain::Explanation;
use sched_core::{
    ExceptionType, ExtKey, LoadTarget, NodeKey, OpKey, OperationScheduleStatus, OrderRef,
    SchedOrder, SchedTime, SchedTransfer, ScheduledOperation, ScheduledTransfer, SchedulingResult,
    TransferRef, apply_lag,
};
use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::control::RunHandle;
use crate::convert::{Clock, Code, uuid};
use crate::{Error, Extracted, error};

// These messages come from the database layer.
const EXPIRED_LOT: &str = "expired_lot";
const INVALID_DATA: &str = "invalid_data";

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
    /// Scheduled and ejected orders from all three sources.
    pub orders: u64,
    /// Scheduled and ejected transfers from all three sources.
    pub transfers: u64,
    /// Transfers that arrive after their due time.
    pub late_transfers: u64,
}

// Bound the column arrays and SQLx protocol message for each statement.
const BATCH_SIZE: usize = 10_000;

// Transpose whole rows so UNNEST never pads a shorter array with NULLs.
macro_rules! ledger {
    ($row:ident, $table:literal, { $($column:ident: $ty:ty),+ $(,)? }) => {
        struct $row {
            $($column: $ty),+
        }

        impl $row {
            async fn insert(db: &mut PgConnection, rows: Vec<Self>) -> Result<u64, Error> {
                let mut rows = rows.into_iter();
                let mut total = 0;
                while !rows.as_slice().is_empty() {
                    let count = rows.len().min(BATCH_SIZE);
                    $(let mut $column = Vec::with_capacity(count);)+
                    for row in rows.by_ref().take(count) {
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
                    let written = sql.build().execute(&mut *db).await?.rows_affected();
                    if usize::try_from(written) != Ok(count) {
                        return Err(error::invalid_result(concat!("incomplete insert into ", $table)));
                    }
                    total += written;
                }
                Ok(total)
            }
        }
    };
}

mod explain;

ledger!(Order, "sched_order", {
    id: Uuid,
    sched_run_id: Uuid,
    work_order_id: Option<Uuid>,
    firm_planned_order_id: Option<Uuid>,
    planned_order_id: Option<Uuid>,
    durable_key: String,
    item_id: Uuid,
    site_location_id: Uuid,
    qty: Decimal,
    priority: i32,
    due_at: DateTime<Utc>,
    earliest_start_at: Option<DateTime<Utc>>,
});

struct Step {
    remaining_qty: Decimal,
    sched_order_id: Uuid,
    line_number: i32,
    schedule_id: Option<Uuid>,
}

ledger!(Operation, "sched_operation_schedule", {
    id: Uuid,
    sched_run_id: Uuid,
    sched_order_id: Uuid,
    line_number: i32,
    work_order_operation_id: Option<Uuid>,
    bom_operation_id: Option<Uuid>,
    scheduled_start_at: Option<DateTime<Utc>>,
    scheduled_end_at: Option<DateTime<Utc>>,
    setup_s: i32,
    run_s: i32,
    remaining_qty: Option<Decimal>,
    late_s: i64,
    status: &'static str,
    status_reason: Option<&'static str>,
});

ledger!(Transfer, "sched_transfer", {
    id: Uuid,
    sched_run_id: Uuid,
    planned_order_id: Option<Uuid>,
    firm_planned_order_id: Option<Uuid>,
    transfer_order_line_id: Option<Uuid>,
    durable_key: String,
    item_id: Uuid,
    src_site_location_id: Uuid,
    dst_site_location_id: Uuid,
    qty: Decimal,
    planned_dispatch_at: Option<DateTime<Utc>>,
    due_at: DateTime<Utc>,
    dispatch_at: Option<DateTime<Utc>>,
    arrival_at: Option<DateTime<Utc>>,
    available_at: Option<DateTime<Utc>>,
    late_s: i64,
    status: &'static str,
    status_reason: Option<&'static str>,
    supplying_operation_schedule_id: Option<Uuid>,
    receiving_operation_schedule_id: Option<Uuid>,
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
    capacity_s: i64,
    load_s: i64,
});

ledger!(Capability, "sched_capacity_load_capability", {
    capacity_load_id: Uuid,
    capability_id: Uuid,
});

ledger!(Exception, "sched_exception_message", {
    id: Uuid,
    sched_run_id: Uuid,
    sched_order_id: Option<Uuid>,
    operation_schedule_id: Option<Uuid>,
    sched_transfer_id: Option<Uuid>,
    resource_id: Option<Uuid>,
    group_id: Option<Uuid>,
    exception_type: &'static str,
    reason: String,
    occur_at: Option<DateTime<Utc>>,
});

fn target_ids(target: &LoadTarget) -> Result<(Option<Uuid>, Option<Uuid>), Error> {
    match target {
        LoadTarget::Resource(key) => Ok((Some(uuid(key)?), None)),
        LoadTarget::Group { group_id, .. } => Ok((None, Some(uuid(group_id)?))),
    }
}

fn quantity(value: Decimal) -> Result<Decimal, Error> {
    // PostgreSQL silently rounds excess fractional digits on assignment.
    if value.normalize().scale() > 6 || value.abs() >= Decimal::from(1_000_000_000_000_i64) {
        return Err(error::invalid_result(format!(
            "qty value {value} does not fit numeric(18, 6) exactly"
        )));
    }
    Ok(value)
}

fn integer<T: TryFrom<u64>>(column: &str, value: u64) -> Result<T, Error> {
    T::try_from(value)
        .map_err(|_| error::invalid_result(format!("{column} value {value} exceeds integer range")))
}

type PreparedOrders<'a> = (
    Vec<Order>,
    BTreeMap<OpKey, Step>,
    BTreeMap<&'a OrderRef, Uuid>,
);

fn prepare_orders(
    sched_run_id: Uuid,
    clock: Clock,
    extracted: &Extracted,
) -> Result<PreparedOrders<'_>, Error> {
    let mut steps = BTreeMap::new();
    let mut orders =
        Vec::with_capacity(extracted.snapshot.orders.len() + extracted.ejected_orders.len());
    let mut order_ids = BTreeMap::new();
    let ejected = extracted.ejected_orders.iter().map(|e| &e.order);
    for order in extracted.snapshot.orders.iter().chain(ejected) {
        let id = Uuid::now_v7();
        let (work_order_id, firm_planned_order_id, planned_order_id) = match &order.order_ref {
            OrderRef::WorkOrder(key) => (Some(uuid(key)?), None, None),
            OrderRef::FirmPlannedOrder(key) => (None, Some(uuid(key)?), None),
            OrderRef::PlannedOrder(key) => (None, None, Some(uuid(key)?)),
        };
        order_ids.insert(&order.order_ref, id);
        orders.push(Order {
            id,
            sched_run_id,
            work_order_id,
            firm_planned_order_id,
            planned_order_id,
            durable_key: order.durable_key.clone(),
            item_id: uuid(&order.item_id)?,
            site_location_id: uuid(&order.site_location_id)?,
            qty: quantity(order.quantity)?,
            priority: order.priority,
            due_at: clock.to_utc(order.due_at)?,
            earliest_start_at: order
                .earliest_start_at
                .map(|t| clock.to_utc(t))
                .transpose()?,
        });
        for op in &order.operations {
            let key = OpKey {
                order_ref: order.order_ref.clone(),
                op_id: op.op_id.clone(),
            };
            let step = Step {
                remaining_qty: op.remaining_qty,
                sched_order_id: id,
                line_number: op.line_number,
                schedule_id: None,
            };
            if steps.insert(key, step).is_some() {
                return Err(error::invalid_result("duplicate snapshot operation"));
            }
        }
    }
    Ok((orders, steps, order_ids))
}

// An unscheduled row keeps its plan. The caller adds the trip.
fn transfer_row(
    sched_run_id: Uuid,
    clock: Clock,
    transfer: &SchedTransfer,
    status_reason: Option<&'static str>,
) -> Result<Transfer, Error> {
    let (planned_order_id, firm_planned_order_id, transfer_order_line_id) =
        match &transfer.transfer_ref {
            TransferRef::PlannedOrder(key) => (Some(uuid(key)?), None, None),
            TransferRef::FirmPlannedOrder(key) => (None, Some(uuid(key)?), None),
            TransferRef::TransferOrderLine(key) => (None, None, Some(uuid(key)?)),
        };
    Ok(Transfer {
        id: Uuid::now_v7(),
        sched_run_id,
        planned_order_id,
        firm_planned_order_id,
        transfer_order_line_id,
        durable_key: transfer.durable_key.clone(),
        item_id: uuid(&transfer.item_id)?,
        src_site_location_id: uuid(&transfer.src_site_location_id)?,
        dst_site_location_id: uuid(&transfer.dst_site_location_id)?,
        qty: quantity(transfer.quantity)?,
        planned_dispatch_at: transfer
            .planned_dispatch_at
            .map(|t| clock.to_utc(t))
            .transpose()?,
        due_at: clock.to_utc(transfer.due_at)?,
        dispatch_at: None,
        arrival_at: None,
        available_at: None,
        late_s: 0,
        status: OperationScheduleStatus::Unscheduled.code(),
        status_reason,
        supplying_operation_schedule_id: None,
        receiving_operation_schedule_id: None,
    })
}

/// Operations with an edge to each transfer.
fn suppliers(extracted: &Extracted) -> BTreeMap<&TransferRef, BTreeSet<&OpKey>> {
    let mut result = BTreeMap::new();
    for edge in &extracted.snapshot.precedence_edges {
        if let (NodeKey::Operation(op), NodeKey::Transfer(transfer)) =
            (&edge.predecessor, &edge.successor)
        {
            let supplies: &mut BTreeSet<_> = result.entry(transfer).or_default();
            supplies.insert(op);
        }
    }
    result
}

fn prepare_transfers(
    sched_run_id: Uuid,
    clock: Clock,
    extracted: &Extracted,
    result: &SchedulingResult,
    schedule_id: impl Fn(&OpKey) -> Result<Uuid, Error>,
) -> Result<Vec<Transfer>, Error> {
    let mut trips: BTreeMap<&TransferRef, &ScheduledTransfer> = BTreeMap::new();
    for trip in &result.transfers {
        if trips.insert(&trip.transfer_ref, trip).is_some() {
            return Err(error::invalid_result(format!(
                "duplicate transfer {:?}",
                trip.transfer_ref
            )));
        }
    }
    // Most runs have no transfer and need none of the indexes below.
    if trips.is_empty()
        && extracted.snapshot.transfers.is_empty()
        && extracted.ejected_transfers.is_empty()
    {
        return Ok(Vec::new());
    }
    let shared = sched_core::shared::replay(&extracted.snapshot, result)?;
    let suppliers = suppliers(extracted);
    // Equal times need an order that does not depend on identifiers.
    let orders = extracted.snapshot.orders.iter();
    let names: BTreeMap<_, _> = orders.map(|o| (&o.order_ref, &o.durable_key)).collect();
    let operations: BTreeMap<&OpKey, &ScheduledOperation> = result
        .operations
        .iter()
        .map(|op| (&op.op_key, op))
        .collect();
    let mut transfers =
        Vec::with_capacity(extracted.snapshot.transfers.len() + extracted.ejected_transfers.len());
    for transfer in &extracted.snapshot.transfers {
        let id = &transfer.transfer_ref;
        let trip = trips
            .remove(id)
            .ok_or_else(|| error::invalid_result(format!("missing result for transfer {id:?}")))?;
        let reason = trip.status_reason.as_ref().map(Code::code);
        let mut row = transfer_row(sched_run_id, clock, transfer, reason)?;
        if trip.status == OperationScheduleStatus::Scheduled {
            let (Some(dispatch), Some(arrival)) = (trip.dispatch_at, trip.arrival_at) else {
                return Err(error::invalid_result(format!(
                    "no trip for transfer {id:?}"
                )));
            };
            let receipt = extracted
                .receipts
                .get(id)
                .ok_or_else(|| error::invalid_result(format!("no receipt for {id:?}")))?;
            let days = extracted
                .receiving_days
                .get(&transfer.dst_site_location_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            // The lag counts working days, so the horizon has no effect.
            let available = apply_lag(
                arrival,
                &receipt.lag,
                days,
                extracted.snapshot.config.horizon_end_at,
            );
            let supplying = suppliers
                .get(id)
                .into_iter()
                .flatten()
                .copied()
                .chain(shared.suppliers.get(id).into_iter().flatten())
                .filter_map(|op| operations.get(op))
                .filter(|op| op.scheduled_end_at.is_some())
                .max_by_key(|op| {
                    (
                        op.scheduled_end_at,
                        std::cmp::Reverse(names.get(&op.op_key.order_ref)),
                    )
                });
            let receiving = receipt
                .users
                .iter()
                .chain(shared.users.get(id).into_iter().flatten())
                .filter_map(|op| operations.get(op))
                .filter(|op| op.scheduled_start_at.is_some())
                .min_by_key(|op| (op.scheduled_start_at, names.get(&op.op_key.order_ref)));
            row.status = trip.status.code();
            row.dispatch_at = Some(clock.to_utc(dispatch)?);
            row.arrival_at = Some(clock.to_utc(arrival)?);
            row.available_at = available.map(|t| clock.to_utc(t)).transpose()?;
            row.late_s = integer("transfer late_s", trip.late_s)?;
            row.supplying_operation_schedule_id =
                supplying.map(|op| schedule_id(&op.op_key)).transpose()?;
            row.receiving_operation_schedule_id =
                receiving.map(|op| schedule_id(&op.op_key)).transpose()?;
        }
        transfers.push(row);
    }
    if let Some(id) = trips.keys().next() {
        return Err(error::invalid_result(format!(
            "transfer absent from snapshot {id:?}"
        )));
    }
    for ejected in &extracted.ejected_transfers {
        let transfer = &ejected.transfer;
        transfers.push(transfer_row(
            sched_run_id,
            clock,
            transfer,
            Some(INVALID_DATA),
        )?);
    }
    Ok(transfers)
}

/// Names the ejected supplies and unavailable parts that block a node.
fn blocked_by(extracted: &Extracted, node: &NodeKey) -> String {
    let mut text = String::new();
    if let Some(parts) = extracted.unavailable_parts.get(node) {
        let names: Vec<_> = parts.iter().map(String::as_str).collect();
        text.push_str(&format!(" It needs {}.", names.join(", ")));
    }
    if let Some(supplies) = extracted.ejected_supplies.get(node) {
        let keys: Vec<_> = supplies.iter().map(String::as_str).collect();
        match keys.as_slice() {
            [] => {}
            [key] => text.push_str(&format!(" It waits for {key}, which has invalid data.")),
            [others @ .., last] => text.push_str(&format!(
                " It waits for {} and {last}, which have invalid data.",
                others.join(", ")
            )),
        }
    }
    text
}

pub(crate) async fn persist(
    db: &mut PgConnection,
    run: &RunHandle,
    extracted: &Extracted,
    result: &SchedulingResult,
    explanation: Option<&Explanation>,
) -> Result<PersistSummary, Error> {
    let sched_run_id = run.run_id();
    let clock = Clock::new(run.options().extract.snapshot_at);
    let (orders, mut steps, order_ids) = prepare_orders(sched_run_id, clock, extracted)?;

    let mut operations = Vec::with_capacity(result.operations.len());
    for r in &result.operations {
        let id = Uuid::now_v7();
        let step = steps.get_mut(&r.op_key).ok_or_else(|| {
            error::invalid_result(format!("operation absent from snapshot {:?}", r.op_key))
        })?;
        if step.schedule_id.replace(id).is_some() {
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
                    r.scheduled_start_at.map(|s| clock.to_utc(s)).transpose()?,
                    r.scheduled_end_at.map(|s| clock.to_utc(s)).transpose()?,
                )
            };
        let op = uuid(&r.op_key.op_id)?;
        let work = matches!(r.op_key.order_ref, OrderRef::WorkOrder(_));
        operations.push(Operation {
            id,
            sched_run_id,
            sched_order_id: step.sched_order_id,
            line_number: step.line_number,
            work_order_operation_id: work.then_some(op),
            bom_operation_id: (!work).then_some(op),
            scheduled_start_at,
            scheduled_end_at,
            setup_s: integer("operation setup_s", r.setup_s)?,
            run_s: integer("operation run_s", r.run_s)?,
            remaining_qty: work.then_some(step.remaining_qty),
            late_s: integer("operation late_s", r.late_s)?,
            status: r.status.code(),
            status_reason: r.status_reason.as_ref().map(Code::code),
        });
    }
    let operation_ids: Vec<_> = operations.iter().map(|op| op.id).collect();
    let mut notices = Vec::new();
    for ejected in &extracted.ejected_orders {
        let sched_order_id = order_ids[&ejected.order.order_ref];
        for message in &ejected.messages {
            notices.push((sched_order_id, None, message));
        }
        let work = matches!(ejected.order.order_ref, OrderRef::WorkOrder(_));
        for op in &ejected.operations {
            let id = Uuid::now_v7();
            operations.push(Operation {
                id,
                sched_run_id,
                sched_order_id,
                line_number: op.line_number,
                work_order_operation_id: work.then_some(op.op_id),
                bom_operation_id: (!work).then_some(op.op_id),
                scheduled_start_at: None,
                scheduled_end_at: None,
                setup_s: 0,
                run_s: 0,
                remaining_qty: None,
                late_s: 0,
                status: OperationScheduleStatus::Unscheduled.code(),
                status_reason: Some(INVALID_DATA),
            });
            for message in &op.messages {
                notices.push((sched_order_id, Some(id), message));
            }
        }
    }
    let orders = Order::insert(db, orders).await?;
    let operations = Operation::insert(db, operations).await?;

    let schedule_id = |key: &OpKey| {
        steps
            .get(key)
            .and_then(|step| step.schedule_id)
            .ok_or_else(|| error::invalid_result(format!("unknown operation schedule {key:?}")))
    };
    let transfers = prepare_transfers(sched_run_id, clock, extracted, result, schedule_id)?;
    let late_transfers = transfers.iter().map(|t| u64::from(t.late_s > 0)).sum();
    let transfer_ids: BTreeMap<_, _> = extracted
        .snapshot
        .transfers
        .iter()
        .chain(extracted.ejected_transfers.iter().map(|e| &e.transfer))
        .zip(&transfers)
        .map(|(transfer, row)| (&transfer.transfer_ref, row.id))
        .collect();
    let transfers = Transfer::insert(db, transfers).await?;
    let mut bookings = Vec::with_capacity(result.bookings.len());
    for r in &result.bookings {
        let (resource_id, group_id) = target_ids(&r.target)?;
        bookings.push(Booking {
            id: Uuid::now_v7(),
            sched_run_id,
            operation_schedule_id: schedule_id(&r.op_key)?,
            req_line_number: r.req_line_number,
            resource_id,
            group_id,
            phase: r.phase.code(),
            quantity: integer("booking quantity", u64::from(r.quantity))?,
            segment_start_at: clock.to_utc(r.start_at)?,
            segment_end_at: clock.to_utc(r.end_at)?,
        });
    }
    let bookings = Booking::insert(db, bookings).await?;

    let mut loads = Vec::with_capacity(result.load_buckets.len());
    let mut capabilities = Vec::new();
    for r in &result.load_buckets {
        let id = Uuid::now_v7();
        let (resource_id, group_id) = target_ids(&r.target)?;
        if let LoadTarget::Group {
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
            bucket_start_at: clock.to_utc(r.bucket_start_at)?,
            bucket_end_at: clock.to_utc(r.bucket_end_at)?,
            capacity_s: integer("capacity load capacity_s", r.capacity_s)?,
            load_s: integer("capacity load load_s", r.load_s)?,
        });
    }
    let load_rows = Load::insert(db, loads).await?;
    Capability::insert(db, capabilities).await?;

    let mut exceptions = Vec::with_capacity(result.exceptions.len());
    for r in &result.exceptions {
        let order_ref = r
            .order_ref
            .as_ref()
            .or_else(|| r.op_key.as_ref().map(|op| &op.order_ref));
        let sched_order_id = order_ref
            .map(|key| {
                order_ids
                    .get(key)
                    .copied()
                    .ok_or_else(|| error::invalid_result(format!("unknown order {key:?}")))
            })
            .transpose()?;
        let (resource_id, group_id) = match &r.target {
            Some(target) => target_ids(target)?,
            None => (None, None),
        };
        let sched_transfer_id = r
            .transfer_ref
            .as_ref()
            .map(|key| {
                transfer_ids
                    .get(key)
                    .copied()
                    .ok_or_else(|| error::invalid_result(format!("unknown transfer {key:?}")))
            })
            .transpose()?;
        let mut reason = r.reason.clone();
        if r.exception_type == ExceptionType::MaterialUnavailable {
            let transfer = r.transfer_ref.clone().map(NodeKey::from);
            if let Some(node) = r.op_key.clone().map(NodeKey::from).or(transfer) {
                reason.push_str(&blocked_by(extracted, &node));
            }
        }
        exceptions.push(Exception {
            id: Uuid::now_v7(),
            sched_run_id,
            sched_order_id,
            operation_schedule_id: r.op_key.as_ref().map(schedule_id).transpose()?,
            sched_transfer_id,
            resource_id,
            group_id,
            exception_type: r.exception_type.code(),
            reason,
            occur_at: r.occur_at.map(|s| clock.to_utc(s)).transpose()?,
        });
    }
    for (sched_order_id, operation_schedule_id, message) in notices {
        exceptions.push(Exception {
            id: Uuid::now_v7(),
            sched_run_id,
            sched_order_id: Some(sched_order_id),
            operation_schedule_id,
            sched_transfer_id: None,
            resource_id: None,
            group_id: None,
            exception_type: INVALID_DATA,
            reason: message.clone(),
            occur_at: None,
        });
    }
    for ejected in &extracted.ejected_transfers {
        for message in &ejected.messages {
            exceptions.push(Exception {
                id: Uuid::now_v7(),
                sched_run_id,
                sched_order_id: None,
                operation_schedule_id: None,
                sched_transfer_id: Some(transfer_ids[&ejected.transfer.transfer_ref]),
                resource_id: None,
                group_id: None,
                exception_type: INVALID_DATA,
                reason: message.clone(),
                occur_at: None,
            });
        }
    }
    let mut exceptions = Exception::insert(db, exceptions).await?;
    if !extracted.lots.is_empty() {
        let mut operations = Vec::new();
        let mut lots = Vec::new();
        let mut items = Vec::new();
        let mut expirations = Vec::new();
        for (key, inputs) in &extracted.lots {
            let id = schedule_id(key)?;
            for lot in inputs {
                operations.push(id);
                lots.push(&lot.id);
                items.push(&lot.item);
                expirations.push(&lot.expiration_at);
            }
        }
        for start in (0..operations.len()).step_by(BATCH_SIZE) {
            let end = (start + BATCH_SIZE).min(operations.len());
            exceptions += sqlx::query(
                "INSERT INTO sched_exception_message
                     (id, sched_run_id, sched_order_id, operation_schedule_id, exception_type, reason, occur_at)
                 SELECT uuidv7(), s.sched_run_id, s.sched_order_id, s.id, $2,
                        'Lot ' || l.lot || ' for item ' || l.item || ' expired before use. ' ||
                        CASE WHEN isfinite(d.expiry) THEN 'The last usable day was ' || (d.expiry - 1) || '.'
                             ELSE 'There was no last usable day.' END,
                        s.scheduled_start_at
                 FROM unnest($3::uuid[], $4::text[], $5::text[], $6::text[]) l(op, lot, item, expiration)
                 JOIN sched_operation_schedule s ON s.sched_run_id = $1 AND s.id = l.op
                 CROSS JOIN LATERAL (SELECT (l.expiration::timestamptz AT TIME ZONE $7::text)::date AS expiry) d
                 WHERE (s.scheduled_start_at AT TIME ZONE $7::text)::date >= d.expiry",
            )
            .bind(sched_run_id)
            .bind(EXPIRED_LOT)
            .bind(&operations[start..end])
            .bind(&lots[start..end])
            .bind(&items[start..end])
            .bind(&expirations[start..end])
            .bind(&extracted.planning_timezone)
            .execute(&mut *db)
            .await?
            .rows_affected();
        }
    }
    if let Some(explanation) = explanation {
        let stored = explain::Stored {
            sched_run_id,
            clock,
            extracted,
            result,
            operations: &operation_ids,
            orders: &order_ids,
            transfers: &transfer_ids,
        };
        explain::insert(db, &stored, explanation).await?;
    }
    Ok(PersistSummary {
        operations,
        bookings,
        load_rows,
        exceptions,
        orders,
        transfers,
        late_transfers,
    })
}
