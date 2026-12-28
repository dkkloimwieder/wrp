//! Rows of an explained schedule.

use std::collections::{BTreeMap, HashMap};

use chrono::NaiveDate;
use sched_core::ResourceSelector;
use sched_core::explain::{Center, Explanation, Holder, HolderKey, Reason, StartReason};
use sched_core::material::Supply;

use super::{
    BATCH_SIZE, Clock, Code, DateTime, Error, ExtKey, Extracted, INVALID_DATA, OrderRef,
    PgConnection, Postgres, QueryBuilder, SchedOrder, SchedTime, SchedulingResult, TransferRef,
    Utc, Uuid, error, integer, uuid,
};

const NOT_IN_SCHEDULE: &str = "not_in_schedule";
const NO_FIT: &str = "no_fit_in_horizon";

ledger!(StartRow, "sched_start_reason", {
    sched_run_id: Uuid,
    id: Uuid,
    operation_schedule_id: Option<Uuid>,
    sched_transfer_id: Option<Uuid>,
    reason: &'static str,
    holder_operation_id: Option<Uuid>,
    holder_transfer_id: Option<Uuid>,
    holder_item_id: Option<Uuid>,
    holder_order_id: Option<Uuid>,
    ready_at: Option<DateTime<Utc>>,
    first_start_at: Option<DateTime<Utc>>,
    wait_s: Option<i64>,
    improved_start_at: Option<DateTime<Utc>>,
    gain_s: Option<i64>,
    holder_due_later: Option<bool>,
    late_sale: bool,
});

ledger!(GapRow, "sched_gap", {
    sched_run_id: Uuid,
    id: Uuid,
    resource_id: Uuid,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    open_s: i64,
    reason: &'static str,
    next_operation_id: Option<Uuid>,
    next_item_id: Option<Uuid>,
    before_late_sale: bool,
});

ledger!(DayRow, "sched_center_day", {
    sched_run_id: Uuid,
    id: Uuid,
    group_id: Option<Uuid>,
    resource_id: Option<Uuid>,
    day: NaiveDate,
    open_s: i64,
    setup_s: i64,
    run_s: i64,
    held_s: i64,
    wait_s: i64,
    gap_part_s: i64,
    gap_transfer_s: i64,
    gap_supplying_order_s: i64,
    gap_previous_operation_s: i64,
    gap_release_date_s: i64,
    gap_does_not_fit_s: i64,
    gap_no_more_work_s: i64,
    late_sales: i32,
    late_days: i64,
});

ledger!(SaleRow, "sched_sale", {
    sched_run_id: Uuid,
    id: Uuid,
    sales_order_line_id: Uuid,
    sales_order_id: Uuid,
    customer_id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    need_date: NaiveDate,
    status: &'static str,
    usable_at: Option<DateTime<Utc>>,
    late_s: Option<i64>,
    late_days: Option<i32>,
    reason: Option<&'static str>,
    made: bool,
    transferred: bool,
    last_operation_id: Option<Uuid>,
    last_transfer_id: Option<Uuid>,
    last_order_id: Option<Uuid>,
});

ledger!(HolderRow, "sched_holder", {
    sched_run_id: Uuid,
    id: Uuid,
    holder_type: &'static str,
    item_id: Option<Uuid>,
    site_location_id: Option<Uuid>,
    sched_order_id: Option<Uuid>,
    operation_schedule_id: Option<Uuid>,
    sched_transfer_id: Option<Uuid>,
    group_id: Option<Uuid>,
    resource_id: Option<Uuid>,
    late_sales: i32,
    late_s: i64,
    late_days: i64,
    late_sales_own: Option<i32>,
    late_sales_other: Option<i32>,
    late_s_own: Option<i64>,
    late_s_other: Option<i64>,
    late_days_own: Option<i64>,
    late_days_other: Option<i64>,
    unscheduled_sales: Option<i32>,
    gap_s: Option<i64>,
    gap_path_s: i64,
    gap_late_s: i64,
    saved_s_own: Option<i64>,
    saved_s_other: Option<i64>,
    saved_days_own: Option<i64>,
    saved_days_other: Option<i64>,
});

ledger!(HolderSaleRow, "sched_holder_sale", {
    sched_run_id: Uuid,
    holder_id: Uuid,
    sched_sale_id: Uuid,
    own: bool,
    customer_id: Uuid,
    need_date: NaiveDate,
    late_s: Option<i64>,
    late_days: Option<i32>,
    saved_s: Option<i64>,
    saved_days: Option<i32>,
});

/// Stored rows that the explanation refers to.
pub(super) struct Stored<'a> {
    pub(super) sched_run_id: Uuid,
    pub(super) clock: Clock,
    pub(super) extracted: &'a Extracted,
    pub(super) result: &'a SchedulingResult,
    /// Operation schedules in the order of the result.
    pub(super) operations: &'a [Uuid],
    pub(super) orders: &'a BTreeMap<&'a OrderRef, Uuid>,
    pub(super) transfers: &'a BTreeMap<&'a TransferRef, Uuid>,
}

/// Row identifiers of one holder. At most one of them has a value.
#[derive(Default)]
struct HolderIds {
    operation: Option<Uuid>,
    transfer: Option<Uuid>,
    item: Option<Uuid>,
    order: Option<Uuid>,
}

fn reason_code(reason: Reason) -> &'static str {
    match reason {
        Reason::Part => "part",
        Reason::Transfer => "transfer",
        Reason::SupplyingOrder => "supplying_order",
        Reason::PreviousOperation => "previous_operation",
        Reason::ReleaseDate => "release_date",
        Reason::ScheduleStart => "schedule_start",
        Reason::Station => "station",
        Reason::DoesNotFit => "does_not_fit",
        Reason::NoMoreWork => "no_more_work",
        Reason::Unplaced(reason) => reason.code(),
    }
}

fn center_ids(center: &Center) -> Result<(Option<Uuid>, Option<Uuid>), Error> {
    Ok(match center {
        Center::Group(id) => (Some(uuid(id)?), None),
        Center::Resource(id) => (None, Some(uuid(id)?)),
    })
}

fn bigint(column: &str, value: u64) -> Result<i64, Error> {
    integer(column, value)
}

fn optional<T: TryFrom<u64>>(column: &str, value: Option<u64>) -> Result<Option<T>, Error> {
    value.map(|value| integer(column, value)).transpose()
}

fn count(column: &str, value: usize) -> Result<i32, Error> {
    i32::try_from(value)
        .map_err(|_| error::invalid_result(format!("{column} value {value} exceeds integer range")))
}

/// Converts and inserts rows in parts, so only one part is in memory.
macro_rules! insert_rows {
    ($row:ident, $db:expr, $rows:expr) => {{
        let mut rows = $rows;
        loop {
            let part = rows
                .by_ref()
                .take(BATCH_SIZE)
                .collect::<Result<Vec<$row>, Error>>()?;
            if part.is_empty() {
                break;
            }
            $row::insert(&mut *$db, part).await?;
        }
    }};
}

impl Stored<'_> {
    fn time(&self, at: SchedTime) -> Result<DateTime<Utc>, Error> {
        self.clock.to_utc(at)
    }

    fn order(&self, id: &OrderRef) -> Result<Uuid, Error> {
        let row = self.orders.get(id).copied();
        row.ok_or_else(|| error::invalid_result(format!("unknown order {id:?}")))
    }

    fn transfer(&self, id: &TransferRef) -> Result<Uuid, Error> {
        let row = self.transfers.get(id).copied();
        row.ok_or_else(|| error::invalid_result(format!("unknown transfer {id:?}")))
    }

    fn holder(&self, e: &Explanation, holder: Holder) -> Result<HolderIds, Error> {
        let mut ids = HolderIds::default();
        match holder {
            Holder::Operation(index) => ids.operation = Some(self.operations[index]),
            Holder::Transfer(index) => {
                let id = &self.result.transfers[index].transfer_ref;
                ids.transfer = Some(self.transfer(id)?);
            }
            Holder::Part(index) => ids.item = Some(uuid(&e.parts[index].item.id)?),
            Holder::Ejected(index) => match &e.ejected[index] {
                Supply::Order(id) => ids.order = Some(self.order(id)?),
                Supply::Transfer(id) => ids.transfer = Some(self.transfer(id)?),
                supply => {
                    return Err(error::invalid_result(format!("ejected supply {supply:?}")));
                }
            },
        }
        Ok(ids)
    }

    fn start(&self, e: &Explanation, id: Uuid, row: &StartReason) -> Result<StartRow, Error> {
        let holder = row
            .holder
            .map(|holder| self.holder(e, holder))
            .transpose()?;
        let holder = holder.unwrap_or_default();
        let time = |at: Option<SchedTime>| at.map(|at| self.time(at)).transpose();
        Ok(StartRow {
            sched_run_id: self.sched_run_id,
            id,
            operation_schedule_id: None,
            sched_transfer_id: None,
            reason: reason_code(row.reason),
            holder_operation_id: holder.operation,
            holder_transfer_id: holder.transfer,
            holder_item_id: holder.item,
            holder_order_id: holder.order,
            ready_at: time(row.ready_at)?,
            first_start_at: time(row.first_start_at)?,
            wait_s: optional("wait_s", row.wait_s)?,
            improved_start_at: time(row.improved_start_at)?,
            gain_s: optional("gain_s", row.gain_s)?,
            holder_due_later: row.holder_due_later,
            late_sale: row.late_sale,
        })
    }

    fn sale(&self, e: &Explanation, index: usize, id: Uuid) -> Result<SaleRow, Error> {
        let (line, release) = sale_position(e, index);
        let line = &self.extracted.sales[line];
        let sale = &e.sales[index];
        let reason = match (sale.times, sale.last) {
            (Some(_), _) => None,
            (None, None) => Some(NOT_IN_SCHEDULE),
            (None, Some(Holder::Ejected(_))) => Some(INVALID_DATA),
            (None, Some(Holder::Operation(index))) => Some(reason_code(e.operations[index].reason)),
            // A placed transfer can end after the last working day of its destination.
            (None, Some(Holder::Transfer(index))) => Some(match e.transfers[index].reason {
                Reason::Unplaced(reason) => reason.code(),
                _ => NO_FIT,
            }),
            (None, Some(Holder::Part(_))) => {
                return Err(error::invalid_result("a part cannot supply a sale"));
            }
        };
        let last = sale.last.map(|last| self.holder(e, last)).transpose()?;
        let last = last.unwrap_or_default();
        let times = sale.times;
        Ok(SaleRow {
            sched_run_id: self.sched_run_id,
            id,
            sales_order_line_id: line.line_id,
            sales_order_id: line.order_id,
            customer_id: line.customer_id,
            item_id: line.item_id,
            site_location_id: line.site_location_id,
            need_date: line.need_dates[release],
            status: if times.is_some() {
                "scheduled"
            } else {
                "unscheduled"
            },
            usable_at: times.map(|t| self.time(t.usable_at)).transpose()?,
            late_s: times.map(|t| bigint("late_s", t.late_s)).transpose()?,
            late_days: times
                .map(|t| integer("late_days", t.late_days))
                .transpose()?,
            reason,
            made: e.sale_sources[index].0,
            transferred: e.sale_sources[index].1,
            last_operation_id: last.operation,
            last_transfer_id: last.transfer,
            last_order_id: last.order,
        })
    }
}

/// Inserts all rows of an explanation and marks the running run.
///
/// The rows of the schedule itself must be stored first.
pub(super) async fn insert(
    db: &mut PgConnection,
    stored: &Stored<'_>,
    e: &Explanation,
) -> Result<(), Error> {
    let sched_run_id = stored.sched_run_id;
    let operations = stored
        .operations
        .iter()
        .zip(&e.operations)
        .map(|(&id, row)| {
            Ok(StartRow {
                operation_schedule_id: Some(id),
                ..stored.start(e, id, row)?
            })
        });
    let trips = stored.result.transfers.iter().zip(&e.transfers);
    let transfers = trips.map(|(trip, row)| {
        let id = stored.transfer(&trip.transfer_ref)?;
        Ok(StartRow {
            sched_transfer_id: Some(id),
            ..stored.start(e, id, row)?
        })
    });
    insert_rows!(StartRow, db, operations.chain(transfers));

    // Only lookups use this map, so its order does not matter.
    let orders: HashMap<&OrderRef, &SchedOrder> = stored
        .extracted
        .snapshot
        .orders
        .iter()
        .map(|order| (&order.order_ref, order))
        .collect();
    let order_of = |operation: usize| {
        let id = &stored.result.operations[operation].op_key.order_ref;
        orders
            .get(id)
            .copied()
            .ok_or_else(|| error::invalid_result(format!("unknown order {id:?}")))
    };
    let stations = e.stations.iter().map(uuid).collect::<Result<Vec<_>, _>>()?;
    let gaps = e.gaps.iter().map(|gap| {
        let item = gap.next.map(|next| uuid(&order_of(next)?.item_id));
        Ok(GapRow {
            sched_run_id,
            id: Uuid::now_v7(),
            resource_id: stations[gap.station],
            start_at: stored.time(gap.start_at)?,
            end_at: stored.time(gap.end_at)?,
            open_s: bigint("open_s", gap.open_s)?,
            reason: reason_code(gap.reason),
            next_operation_id: gap.next.map(|next| stored.operations[next]),
            next_item_id: item.transpose()?,
            before_late_sale: gap.before_late_sale,
        })
    });
    insert_rows!(GapRow, db, gaps);

    let centers = e
        .centers
        .iter()
        .map(center_ids)
        .collect::<Result<Vec<_>, _>>()?;
    let days = e.center_days.iter().map(|row| {
        let (group_id, resource_id) = centers[row.center];
        let ExtKey(day) = &row.bucket_id;
        Ok(DayRow {
            sched_run_id,
            id: Uuid::now_v7(),
            group_id,
            resource_id,
            day: day
                .parse()
                .map_err(|_| error::invalid_result(format!("load bucket {day} is no date")))?,
            open_s: bigint("open_s", row.open_s)?,
            setup_s: bigint("setup_s", row.setup_s)?,
            run_s: bigint("run_s", row.run_s)?,
            held_s: bigint("held_s", row.held_s)?,
            wait_s: bigint("wait_s", row.wait_s)?,
            gap_part_s: bigint("gap_part_s", row.gaps.part)?,
            gap_transfer_s: bigint("gap_transfer_s", row.gaps.transfer)?,
            gap_supplying_order_s: bigint("gap_supplying_order_s", row.gaps.supplying_order)?,
            gap_previous_operation_s: bigint(
                "gap_previous_operation_s",
                row.gaps.previous_operation,
            )?,
            gap_release_date_s: bigint("gap_release_date_s", row.gaps.release_date)?,
            gap_does_not_fit_s: bigint("gap_does_not_fit_s", row.gaps.does_not_fit)?,
            gap_no_more_work_s: bigint("gap_no_more_work_s", row.gaps.no_more_work)?,
            late_sales: integer("late_sales", row.late_sales)?,
            late_days: bigint("late_days", row.late_days)?,
        })
    });
    insert_rows!(DayRow, db, days);

    let ids = |count: usize| -> Vec<Uuid> { (0..count).map(|_| Uuid::now_v7()).collect() };
    let sale_ids = ids(e.sales.len());
    let sales = sale_ids.iter().enumerate();
    let sales = sales.map(|(index, &id)| stored.sale(e, index, id));
    insert_rows!(SaleRow, db, sales);

    let holder_ids = ids(e.holders.len());
    let holders = e.holders.iter().zip(&holder_ids).map(|(row, &id)| {
        let mut ids = HolderIds::default();
        let mut site_location_id = None;
        let mut center = (None, None);
        let holder_type = match &row.holder {
            HolderKey::Part(index) => {
                let part = &e.parts[*index];
                ids.item = Some(uuid(&part.item.id)?);
                site_location_id = Some(uuid(&part.site_location_id)?);
                "part"
            }
            HolderKey::Order(id) => {
                ids.order = Some(stored.order(id)?);
                "order"
            }
            HolderKey::Operation(index) => {
                ids.operation = Some(stored.operations[*index]);
                let key = &stored.result.operations[*index].op_key;
                let steps = &order_of(*index)?.operations;
                let step = steps.iter().find(|op| op.op_id == key.op_id);
                center = match step.map(|op| &op.requirements[0].selector) {
                    Some(ResourceSelector::Group { group_id, .. }) => (Some(uuid(group_id)?), None),
                    Some(ResourceSelector::Specific(id)) => (None, Some(uuid(id)?)),
                    None => {
                        return Err(error::invalid_result(format!("unknown operation {key:?}")));
                    }
                };
                "operation"
            }
            HolderKey::Transfer(id) => {
                ids.transfer = Some(stored.transfer(id)?);
                "transfer"
            }
            HolderKey::Center(index) => {
                center = centers[*index];
                "work_center"
            }
        };
        let late = row.late;
        let own = row.own;
        let saved = row.saved;
        Ok(HolderRow {
            sched_run_id,
            id,
            holder_type,
            item_id: ids.item,
            site_location_id,
            sched_order_id: ids.order,
            operation_schedule_id: ids.operation,
            sched_transfer_id: ids.transfer,
            group_id: center.0,
            resource_id: center.1,
            late_sales: integer("late_sales", late.sales)?,
            late_s: bigint("late_s", late.seconds)?,
            late_days: bigint("late_days", late.days)?,
            late_sales_own: optional("late_sales_own", own.map(|own| own.sales))?,
            late_sales_other: optional("late_sales_other", own.map(|own| late.sales - own.sales))?,
            late_s_own: optional("late_s_own", own.map(|own| own.seconds))?,
            late_s_other: optional("late_s_other", own.map(|own| late.seconds - own.seconds))?,
            late_days_own: optional("late_days_own", own.map(|own| own.days))?,
            late_days_other: optional("late_days_other", own.map(|own| late.days - own.days))?,
            unscheduled_sales: optional("unscheduled_sales", row.unscheduled_sales)?,
            gap_s: optional("gap_s", row.gap_s)?,
            gap_path_s: bigint("gap_path_s", row.gap_path_s)?,
            gap_late_s: bigint("gap_late_s", row.gap_late_s)?,
            saved_s_own: optional("saved_s_own", saved.map(|s| s.own.seconds))?,
            saved_s_other: optional("saved_s_other", saved.map(|s| s.other.seconds))?,
            saved_days_own: optional("saved_days_own", saved.map(|s| s.own.days))?,
            saved_days_other: optional("saved_days_other", saved.map(|s| s.other.days))?,
        })
    });
    insert_rows!(HolderRow, db, holders);

    let pairs = e.holder_sales.iter().map(|pair| {
        let (line, release) = sale_position(e, pair.sale);
        let line = &stored.extracted.sales[line];
        let sale = &e.sales[pair.sale];
        Ok(HolderSaleRow {
            sched_run_id,
            holder_id: holder_ids[pair.holder],
            sched_sale_id: sale_ids[pair.sale],
            own: pair.own,
            customer_id: line.customer_id,
            need_date: line.need_dates[release],
            late_s: optional("late_s", sale.times.map(|t| t.late_s))?,
            late_days: optional("late_days", sale.times.map(|t| t.late_days))?,
            saved_s: optional("saved_s", pair.saved.map(|s| s.seconds))?,
            saved_days: optional("saved_days", pair.saved.map(|s| s.days))?,
        })
    });
    insert_rows!(HolderSaleRow, db, pairs);

    sqlx::query(
        "UPDATE sched_run SET explained = true, part_holders = $2, order_holders = $3,
                operation_holders = $4, transfer_holders = $5, work_center_holders = $6,
                saved_stopped = $7
         WHERE id = $1",
    )
    .bind(sched_run_id)
    .bind(count("part_holders", e.counts.parts)?)
    .bind(count("order_holders", e.counts.orders)?)
    .bind(count("operation_holders", e.counts.operations)?)
    .bind(count("transfer_holders", e.counts.transfers)?)
    .bind(count("work_center_holders", e.counts.work_centers)?)
    .bind(e.saved_stopped)
    .execute(db)
    .await?;
    Ok(())
}

fn sale_position(e: &Explanation, index: usize) -> (usize, usize) {
    let j = e.sales[index].supply;
    e.sale_rows
        .get(index)
        .map_or((index, j), |(i, positions)| (*i, positions[j]))
}
