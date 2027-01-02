//! Atomic persistence of section 3.3 planning outputs and their run-local links.

mod load;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, Days, NaiveDate};
use mrp_core::{
    ActionMessage, ActionTarget, ActionType, CompactPlanningResult, DemandRef, EnabledSupply,
    ExtKey, OrderType, PeggingType, PeggingView, PlannedOrderId, PlannedOrderView, ReqId,
    RequirementView, SupplyRef, SupplyType, TriggerType,
};
use rust_decimal::Decimal;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::control::{self, RunHandle, RunStage};
use crate::{Error, error};

pub use load::load_run;

/// Rows written in one committed persistence transaction.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PersistSummary {
    /// Planned lots.
    pub planned_orders: u64,
    /// Operation days booked by new lots.
    pub planned_order_loads: u64,
    /// Loaded days of finite centers.
    pub capacity_loads: u64,
    /// Distinct supplies referenced by this run.
    pub supplies: u64,
    /// Original and derived needs.
    pub requirements: u64,
    /// Supply assignments.
    pub peggings: u64,
    /// Planner messages.
    pub actions: u64,
}

// Bound the column arrays and SQLx protocol message for each statement.
const BATCH_SIZE: usize = 10_000;

// Use one column list for both directions. Transpose complete rows into typed
// arrays together so UNNEST never pads a shorter column with NULLs.
macro_rules! insert_rows {
    ($row:ident, $table:literal, { $($column:ident: $ty:ty),+ $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
        pub(crate) struct $row {
            $(pub(crate) $column: $ty),+
        }

        impl $row {
            async fn insert(
                db: &mut PgConnection,
                run: Uuid,
                rows: &mut (dyn Iterator<Item = Result<Self, Error>> + Send),
                batch_size: usize,
            ) -> Result<u64, Error> {
                let mut rows = rows.peekable();
                let mut total = 0;
                while rows.peek().is_some() {
                    let capacity = rows.size_hint().1.unwrap_or(batch_size).min(batch_size);
                    $(let mut $column = Vec::with_capacity(capacity);)+
                    let mut count = 0;
                    for row in rows.by_ref().take(batch_size) {
                        let row = row?;
                        $($column.push(row.$column);)+
                        count += 1;
                    }
                    let mut sql = QueryBuilder::<Postgres>::new(concat!(
                        "INSERT INTO ", $table, " (mrp_run_id, ", stringify!($($column),+), ") SELECT "
                    ));
                    sql.push_bind(run).push(", * FROM UNNEST(");
                    let mut args = sql.separated(", ");
                    $(args.push_bind($column);)+
                    let written = sql.push(")").build().execute(&mut *db).await?.rows_affected();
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

insert_rows!(RunOperation, "mrp_run_operation", {
    bom_revision_id: Uuid,
    bom_operation_id: Uuid,
    position: i32,
    operation_yield_pct: Decimal,
    input_pct: Decimal,
});

insert_rows!(RunComponent, "mrp_run_component", {
    bom_revision_id: Uuid,
    bom_operation_line_id: Uuid,
    consuming_operation_id: Uuid,
    quantity_per_unit: Decimal,
    conversion_rate: Decimal,
    component_stock_rate: Option<Decimal>,
    component_yield_pct: Decimal,
    variable_consumption: bool,
});

macro_rules! ledger {
    ($row:ident, $table:literal, $columns:tt) => {
        ledger!($row, $table, "id", $columns);
    };
    ($row:ident, $table:literal, $order:literal, { $($column:ident: $ty:ty),+ $(,)? }) => {
        insert_rows!($row, $table, { $($column: $ty),+ });
        impl $row {
            async fn load(db: &mut PgConnection, run: Uuid) -> Result<Vec<Self>, Error> {
                Ok(sqlx::query_as(concat!(
                    "SELECT ", stringify!($($column),+), " FROM ", $table,
                    " WHERE mrp_run_id = $1 ORDER BY ", $order
                )).bind(run).fetch_all(db).await?)
            }
        }
    };
}

ledger!(Order, "mrp_planned_order", {
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    item_source_id: Uuid,
    order_type: String,
    intercompany: bool,
    vendor_id: Option<Uuid>,
    src_site_location_id: Option<Uuid>,
    bom_id: Option<Uuid>,
    bom_revision_id: Option<Uuid>,
    split_index: i32,
    quantity: Decimal,
    start_qty: Decimal,
    parent_stock_rate: Option<Decimal>,
    required_release_date: NaiveDate,
    release_date: NaiveDate,
    receipt_date: NaiveDate,
    mrp_start_date: Option<NaiveDate>,
    mrp_due_date: Option<NaiveDate>,
    available_date: NaiveDate,
    projected_available_date: Option<NaiveDate>,
    past_due: bool,
    trigger_type: String,
});

ledger!(OrderLoad, "mrp_planned_order_load", "planned_order_id, bom_operation_id, load_date", {
    planned_order_id: Uuid,
    bom_operation_id: Uuid,
    work_center_id: Uuid,
    load_date: NaiveDate,
    load_s: i64,
});

ledger!(CenterLoad, "mrp_capacity_load", "work_center_id, load_date", {
    work_center_id: Uuid,
    load_date: NaiveDate,
    capacity_s: i64,
    existing_s: i64,
    load_s: i64,
});

ledger!(Supply, "mrp_supply", {
    id: Uuid,
    supply_type: String,
    inventory_id: Option<String>,
    lot_id: Option<String>,
    purchase_order_line_id: Option<Uuid>,
    purchase_order_line_release_id: Option<Uuid>,
    work_order_id: Option<Uuid>,
    transfer_order_line_id: Option<Uuid>,
    firm_planned_order_id: Option<Uuid>,
    planned_order_id: Option<Uuid>,
    item_id: Option<Uuid>,
    site_location_id: Option<Uuid>,
    demand_pool_id: Option<Uuid>,
});

ledger!(Need, "mrp_requirement", {
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    demand_sales_order_line_id: Option<Uuid>,
    demand_sales_order_line_release_id: Option<Uuid>,
    demand_forecast_id: Option<Uuid>,
    demand_work_order_operation_line_id: Option<Uuid>,
    demand_transfer_order_line_id: Option<Uuid>,
    demand_firm_planned_order_line_id: Option<Uuid>,
    demand_planned_order_id: Option<Uuid>,
    bom_operation_line_id: Option<Uuid>,
    enables_supply_id: Option<Uuid>,
    parent_requirement_id: Option<Uuid>,
    need_date: NaiveDate,
    required_qty: Decimal,
    covered_on_time_qty: Decimal,
    covered_late_qty: Decimal,
    uncovered_qty: Decimal,
    projected_coverage_date: Option<NaiveDate>,
    at_risk: bool,
});

ledger!(Peg, "mrp_pegging", {
    id: Uuid,
    requirement_id: Uuid,
    pegging_type: String,
    allocation_line_id: Option<Uuid>,
    supply_id: Uuid,
    effective_avail_date: Option<NaiveDate>,
    supply_uncertain: bool,
    pegged_qty: Decimal,
    late: bool,
});

ledger!(Message, "mrp_action_message", {
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    requirement_id: Option<Uuid>,
    supply_id: Option<Uuid>,
    action_type: String,
    scheduled_date: Option<NaiveDate>,
    suggested_date: Option<NaiveDate>,
    scheduled_qty: Option<Decimal>,
    suggested_qty: Option<Decimal>,
    reason: String,
});

// Keep the text CHECK values and their inverse mapping together.
trait Code: Sized {
    fn code(self) -> &'static str;
    fn parse(code: &str) -> Result<Self, Error>;
}

macro_rules! codes {
    ($ty:ident { $($variant:ident => $code:literal),+ $(,)? }) => {
        impl Code for $ty {
            fn code(self) -> &'static str {
                match self { $(Self::$variant => $code),+ }
            }
            fn parse(code: &str) -> Result<Self, Error> {
                match code {
                    $($code => Ok(Self::$variant),)+
                    _ => Err(error::unknown(stringify!($ty), code)),
                }
            }
        }
    };
}

codes!(OrderType { Purchase => "purchase", Work => "work", Transfer => "transfer" });
codes!(PeggingType { Hard => "hard", Soft => "soft" });
codes!(TriggerType {
    MrpShortage => "mrp_shortage",
    SafetyStockRefill => "safety_stock_refill",
    RopTrigger => "rop_trigger",
});
codes!(ActionType {
    Shortage => "shortage",
    LateComponent => "late_component",
    PastDueRelease => "past_due_release",
    EngineeringHold => "engineering_hold",
    BlockedAllocation => "blocked_allocation",
    DependencyCycle => "dependency_cycle",
    RescheduleIn => "reschedule_in",
    RescheduleOut => "reschedule_out",
    ExcessWithinHorizon => "excess_within_horizon",
    Cancel => "cancel",
    DecreaseQty => "decrease_qty",
    ReviewDisplacedReceipt => "review_displaced_receipt",
    CapacityDelay => "capacity_delay",
    ExpiringStock => "expiring_stock",
});
codes!(SupplyType {
    Inventory => "inventory",
    PurchaseOrderLine => "purchase_order_line",
    PurchaseOrderLineRelease => "purchase_order_line_release",
    WorkOrder => "work_order",
    TransferInTransit => "transfer_in_transit",
    TransferAwaitingDispatch => "transfer_awaiting_dispatch",
    FirmPlannedOrder => "firm_planned_order",
    PlannedOrder => "planned_order",
});

pub(crate) fn uuid(key: &ExtKey) -> Result<Uuid, Error> {
    Uuid::parse_str(&key.0)
        .map_err(|_| error::invalid_result(format!("expected a UUID for external key {:?}", key.0)))
}

fn optional(key: Option<&ExtKey>) -> Result<Option<Uuid>, Error> {
    key.map(uuid).transpose()
}

fn lookup<K: Ord + std::fmt::Debug, V: Clone>(map: &BTreeMap<K, V>, id: K) -> Result<V, Error> {
    map.get(&id)
        .cloned()
        .ok_or_else(|| error::invalid_result(format!("unknown run-local reference {id:?}")))
}

// Production streams compact rows. Test callers may supply arbitrary IDs,
// including sparse or reordered rows, through the same validation and inserts.
pub(crate) enum Plan<'a> {
    Compact(Box<CompactPlanningResult<'a>>),
    #[cfg(feature = "test-util")]
    Owned(&'a mrp_core::PlanningResult),
}

impl<'a> Plan<'a> {
    // Caller-supplied rows belong to the test and must survive a retry.
    fn release(&mut self, release: fn(&mut CompactPlanningResult<'a>)) {
        match self {
            Self::Compact(r) => release(r),
            #[cfg(feature = "test-util")]
            Self::Owned(_) => {}
        }
    }

    fn planned_order(&self, i: usize) -> PlannedOrderView<'_> {
        match self {
            Self::Compact(r) => r.planned_order_at(i),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => (&r.planned_orders[i]).into(),
        }
    }

    fn planned_orders(&self) -> impl ExactSizeIterator<Item = PlannedOrderView<'_>> {
        let len = match self {
            Self::Compact(r) => r.planned_orders().len(),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => r.planned_orders.len(),
        };
        (0..len).map(move |i| self.planned_order(i))
    }

    fn peggings(&self) -> impl ExactSizeIterator<Item = PeggingView<'_>> {
        let len = match self {
            Self::Compact(r) => r.peggings().len(),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => r.peggings.len(),
        };
        (0..len).map(move |i| match self {
            Self::Compact(r) => r.pegging_at(i),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => (&r.peggings[i]).into(),
        })
    }
    fn actions(&self) -> &[mrp_core::ActionMessage] {
        match self {
            Self::Compact(r) => r.actions(),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => &r.actions,
        }
    }
    fn planned_order_loads(&self) -> &[mrp_core::PlannedOrderLoad] {
        match self {
            Self::Compact(r) => r.planned_order_loads(),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => &r.planned_order_loads,
        }
    }
    fn capacity_loads(&self) -> &[mrp_core::CapacityLoad] {
        match self {
            Self::Compact(r) => r.capacity_loads(),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => &r.capacity_loads,
        }
    }

    fn requirement(&self, i: usize) -> RequirementView<'_> {
        match self {
            Self::Compact(r) => r.requirement_at(i),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => (&r.requirements[i]).into(),
        }
    }

    fn requirements(&self) -> impl ExactSizeIterator<Item = RequirementView<'_>> {
        let len = match self {
            Self::Compact(r) => r.requirements().len(),
            #[cfg(feature = "test-util")]
            Self::Owned(r) => r.requirements.len(),
        };
        (0..len).map(move |i| self.requirement(i))
    }
}

enum Index<T> {
    Dense(Vec<T>),
    Sparse(BTreeMap<u64, T>),
}

// Store positions so validation never retains a materialized row view.
fn index(len: usize, key: impl Fn(usize) -> u64) -> Result<Index<usize>, Error> {
    let mut sorted: Vec<_> = (0..len).collect();
    sorted.sort_unstable_by_key(|&i| key(i));
    if sorted.iter().zip(1..).all(|(&i, n)| key(i) == n) {
        return Ok(Index::Dense(sorted));
    }
    let map: BTreeMap<_, _> = sorted.into_iter().map(|i| (key(i), i)).collect();
    if map.len() != len {
        return Err(error::invalid_result("duplicate run-local ID"));
    }
    Ok(Index::Sparse(map))
}

fn slot(id: u64) -> Option<usize> {
    usize::try_from(id.checked_sub(1)?).ok()
}

impl<T: Copy> Index<T> {
    fn get(&self, id: u64) -> Result<T, Error> {
        match self {
            Self::Dense(rows) => slot(id).and_then(|i| rows.get(i)),
            Self::Sparse(rows) => rows.get(&id),
        }
        .copied()
        .ok_or_else(|| error::invalid_result(format!("unknown run-local reference {id}")))
    }

    fn assign(self) -> Index<Uuid> {
        match self {
            Self::Dense(rows) => Index::Dense(rows.into_iter().map(|_| Uuid::now_v7()).collect()),
            Self::Sparse(rows) => {
                Index::Sparse(rows.into_keys().map(|id| (id, Uuid::now_v7())).collect())
            }
        }
    }
}

struct Ids {
    orders: Index<Uuid>,
    needs: Index<Uuid>,
    supplies: Supplies,
}

struct Supplies {
    planned: Vec<Option<Uuid>>,
    other: BTreeMap<SupplyRef, Uuid>,
}

impl Supplies {
    fn register(&mut self, source: &SupplyRef) {
        if let SupplyRef::Planned(id) = source
            && let Some(entry) = slot(id.0).and_then(|i| self.planned.get_mut(i))
        {
            entry.get_or_insert_with(Uuid::now_v7);
        } else {
            self.other
                .entry(source.clone())
                .or_insert_with(Uuid::now_v7);
        }
    }

    fn get(&self, source: &SupplyRef) -> Result<Uuid, Error> {
        if let SupplyRef::Planned(id) = source
            && let Some(entry) = slot(id.0).and_then(|i| self.planned.get(i))
        {
            return entry.ok_or_else(|| error::invalid_result("missing planned supply"));
        }
        self.other
            .get(source)
            .copied()
            .ok_or_else(|| error::invalid_result("missing supply"))
    }

    fn rows<'a>(
        &'a self,
        orders: &'a Index<Uuid>,
    ) -> impl Iterator<Item = Result<Supply, Error>> + 'a {
        // Planned is the last SupplyRef variant. Sparse plans use only the tree.
        self.other
            .iter()
            .map(|(source, &id)| supply(orders, source, id))
            .chain((1..).zip(&self.planned).filter_map(|(n, id)| {
                id.map(|id| supply(orders, &SupplyRef::Planned(PlannedOrderId(n)), id))
            }))
    }
}

fn external(supply_type: SupplyType, id: &ExtKey) -> SupplyRef {
    SupplyRef::External {
        supply_type,
        id: id.clone(),
    }
}

fn enabled(supply: &EnabledSupply) -> SupplyRef {
    match supply {
        EnabledSupply::WorkOrder(k) => external(SupplyType::WorkOrder, k),
        EnabledSupply::TransferAwaitingDispatch(k) => {
            external(SupplyType::TransferAwaitingDispatch, k)
        }
        EnabledSupply::FirmPlannedOrder(k) => external(SupplyType::FirmPlannedOrder, k),
        EnabledSupply::PlannedOrder(id) => SupplyRef::Planned(*id),
    }
}

fn target(message: &ActionMessage) -> Option<SupplyRef> {
    Some(match &message.target {
        ActionTarget::ItemSitePool | ActionTarget::Requirement(_) => return None,
        ActionTarget::LotInventory(lot_id) => SupplyRef::LotInventory {
            node: message.node.clone(),
            lot_id: lot_id.clone(),
        },
        ActionTarget::PurchaseOrderLine(k) => external(SupplyType::PurchaseOrderLine, k),
        ActionTarget::PurchaseOrderLineRelease(k) => {
            external(SupplyType::PurchaseOrderLineRelease, k)
        }
        ActionTarget::WorkOrder(k) => external(SupplyType::WorkOrder, k),
        ActionTarget::TransferInTransit(k) => external(SupplyType::TransferInTransit, k),
        ActionTarget::TransferAwaitingDispatch(k) => {
            external(SupplyType::TransferAwaitingDispatch, k)
        }
        ActionTarget::FirmPlannedOrder(k) => external(SupplyType::FirmPlannedOrder, k),
        ActionTarget::PlannedOrder(id) => SupplyRef::Planned(*id),
    })
}

fn supply(orders: &Index<Uuid>, source: &SupplyRef, id: Uuid) -> Result<Supply, Error> {
    let mut row = Supply {
        id,
        ..Supply::default()
    };
    let ty = match source {
        SupplyRef::AggregatedInventory(node) | SupplyRef::LotInventory { node, .. } => {
            row.item_id = Some(uuid(&node.item_id)?);
            row.site_location_id = Some(uuid(&node.site_location_id)?);
            row.demand_pool_id = Some(uuid(&node.demand_pool_id)?);
            if let SupplyRef::LotInventory { lot_id, .. } = source {
                row.lot_id = Some(lot_id.0.clone());
            }
            SupplyType::Inventory
        }
        SupplyRef::HardInventory { inventory_id } => {
            row.inventory_id = Some(inventory_id.0.clone());
            SupplyType::Inventory
        }
        SupplyRef::Planned(order) => {
            row.planned_order_id = Some(orders.get(order.0)?);
            SupplyType::PlannedOrder
        }
        SupplyRef::External { supply_type, id } => {
            let column = match supply_type {
                SupplyType::PurchaseOrderLine => &mut row.purchase_order_line_id,
                SupplyType::PurchaseOrderLineRelease => &mut row.purchase_order_line_release_id,
                SupplyType::WorkOrder => &mut row.work_order_id,
                SupplyType::TransferInTransit | SupplyType::TransferAwaitingDispatch => {
                    &mut row.transfer_order_line_id
                }
                SupplyType::FirmPlannedOrder => &mut row.firm_planned_order_id,
                SupplyType::Inventory | SupplyType::PlannedOrder => {
                    return Err(error::invalid_result(
                        "inventory and planned orders are not external orders",
                    ));
                }
            };
            *column = Some(uuid(id)?);
            *supply_type
        }
    };
    row.supply_type = ty.code().into();
    Ok(row)
}

pub(crate) fn check_quantity(column: &str, value: Decimal) -> Result<(), Error> {
    // numeric(18, 6) allows twelve integer digits. Ignore only trailing zeros.
    if value.normalize().scale() > 6 || value.abs() >= Decimal::from(1_000_000_000_000_i64) {
        return Err(error::invalid_result(format!(
            "{column} value {value} does not fit numeric(18, 6) exactly"
        )));
    }
    Ok(())
}

// PostgreSQL rounds excess fractional digits on assignment, even if the
// resulting coverage buckets still add up. Check the whole plan first.
fn validate_result(
    result: &Plan<'_>,
    routes: &BTreeMap<ExtKey, Vec<RunOperation>>,
    capacity: Option<&mrp_core::CapacityInput>,
    today: NaiveDate,
    weekly: bool,
) -> Result<Ids, Error> {
    // Compact order IDs are defined by their position. Only test inputs can be sparse.
    let orders = match result {
        Plan::Compact(r) => Index::Dense((0..r.planned_orders().len()).collect()),
        #[cfg(feature = "test-util")]
        Plan::Owned(r) => index(r.planned_orders.len(), |i| r.planned_orders[i].id.0)?,
    };
    for order in result.planned_orders() {
        check_quantity("mrp_planned_order.quantity", order.quantity)?;
        check_quantity("mrp_planned_order.start_qty", order.start_qty)?;
    }
    if let Some(input) = capacity {
        let center = |id: &ExtKey| {
            input
                .work_centers
                .get(id)
                .ok_or_else(|| error::invalid_result("unknown load work center"))
        };
        let mut remaining = BTreeMap::new();
        for order in result.planned_orders() {
            if order.order_type == OrderType::Work
                && let Some(route) = order.bom_revision_id.and_then(|id| input.routes.get(id))
            {
                for (index, op) in route.iter().enumerate() {
                    let pct = order
                        .bom_revision_id
                        .and_then(|id| routes.get(id))
                        .and_then(|r| r.get(index))
                        .map(|op| op.input_pct)
                        .unwrap_or(Decimal::ONE_HUNDRED);
                    remaining.insert(
                        (order.id, &op.bom_operation_id, &op.work_center_id),
                        op.required_s(order.start_qty * (pct / Decimal::ONE_HUNDRED))?,
                    );
                }
            }
        }
        let period = |date: NaiveDate| {
            if !weekly {
                return date;
            }
            let offset = date.weekday().num_days_from_monday();
            date.checked_sub_days(Days::new(offset.into()))
                .unwrap_or(NaiveDate::MIN)
                .max(today)
        };
        let mut seconds = BTreeMap::new();
        let mut placed = BTreeSet::new();
        for row in result.planned_order_loads() {
            let order = result.planned_order(orders.get(row.planned_order_id.0)?);
            if order.order_type != OrderType::Work
                || row.load_date < order.release_date
                || row.load_date >= order.receipt_date
                || row.load_s <= 0
            {
                return Err(error::invalid_result("invalid work order load or date"));
            }
            let Some(left) =
                remaining.get_mut(&(order.id, &row.bom_operation_id, &row.work_center_id))
            else {
                return Err(error::invalid_result(
                    "load operation or work center differs from the planned route",
                ));
            };
            *left = left
                .checked_sub(row.load_s)
                .ok_or_else(|| error::invalid_result("operation load overflow"))?;
            placed.insert(order.id);
            if !center(&row.work_center_id)?.unlimited {
                let total = seconds
                    .entry((&row.work_center_id, period(row.load_date)))
                    .or_insert(0_i64);
                *total = total
                    .checked_add(row.load_s)
                    .ok_or_else(|| error::invalid_result("daily load overflow"))?;
            }
        }
        // A late lot has no hours. Every other lot has all of them.
        let mut left = remaining.iter();
        if left.any(|((order, ..), &s)| s != 0 && placed.contains(order)) {
            return Err(error::invalid_result(
                "operation load differs from required seconds",
            ));
        }
        for row in result.capacity_loads() {
            let wc = center(&row.work_center_id)?;
            let days = if weekly {
                7 - row.load_date.weekday().num_days_from_monday()
            } else {
                1
            };
            let limit = (0..days)
                .filter_map(|i| row.load_date.checked_add_days(Days::new(i.into())))
                .try_fold(0i64, |sum, date| sum.checked_add(wc.on(date).bucket_s));
            if wc.unlimited
                || period(row.load_date) != row.load_date
                || Some(row.capacity_s) != limit
            {
                return Err(error::invalid_result(
                    "period capacity differs from the snapshot",
                ));
            }
            let new = seconds
                .remove(&(&row.work_center_id, row.load_date))
                .unwrap_or_default();
            if row.existing_s.checked_add(new) != Some(row.load_s) {
                return Err(error::invalid_result(
                    "capacity load disagrees with operation days",
                ));
            }
        }
        if !seconds.is_empty() {
            return Err(error::invalid_result(
                "missing capacity load for operation day",
            ));
        }
    } else if !result.planned_order_loads().is_empty()
        || !result.capacity_loads().is_empty()
        || result
            .actions()
            .iter()
            .any(|m| m.action_type == ActionType::CapacityDelay)
    {
        return Err(error::invalid_result(
            "capacity output with capacity disabled",
        ));
    }
    let needs = index(result.requirements().len(), |i| result.requirement(i).id.0)?;
    for need in result.requirements() {
        check_quantity("mrp_requirement.required_qty", need.required_qty)?;
        check_quantity(
            "mrp_requirement.covered_on_time_qty",
            need.covered_on_time_qty,
        )?;
        check_quantity("mrp_requirement.covered_late_qty", need.covered_late_qty)?;
        check_quantity("mrp_requirement.uncovered_qty", need.uncovered_qty)?;
        let planned = match *need.demand {
            DemandRef::PlannedWorkOrder(id) => Some((id, OrderType::Work)),
            DemandRef::PlannedTransferOrder(id) => Some((id, OrderType::Transfer)),
            _ => None,
        };
        if let Some((id, expected)) = planned
            && result.planned_order(orders.get(id.0)?).order_type != expected
        {
            return Err(error::invalid_result(format!(
                "demand requires a {expected:?} order at {id:?}"
            )));
        }
    }
    for peg in result.peggings() {
        check_quantity("mrp_pegging.pegged_qty", peg.pegged_qty)?;
        let (SupplyRef::AggregatedInventory(node) | SupplyRef::LotInventory { node, .. }) =
            peg.supply.as_ref()
        else {
            continue;
        };
        if peg.pegging_type == PeggingType::Hard {
            return Err(error::invalid_result(
                "a hard stock peg requires an inventory row",
            ));
        }
        if node != result.requirement(needs.get(peg.requirement_id.0)?).node {
            return Err(error::invalid_result(format!(
                "free inventory node differs from requirement {:?}",
                peg.requirement_id
            )));
        }
    }
    for message in result.actions() {
        if let Some(qty) = message.scheduled_qty {
            check_quantity("mrp_action_message.scheduled_qty", qty)?;
        }
        if let Some(qty) = message.suggested_qty {
            check_quantity("mrp_action_message.suggested_qty", qty)?;
        }
    }
    let orders = orders.assign();
    let needs = needs.assign();
    let mut supplies = Supplies {
        planned: match &orders {
            Index::Dense(rows) => vec![None; rows.len()],
            Index::Sparse(_) => Vec::new(),
        },
        other: BTreeMap::new(),
    };

    // Check all conversions before the first INSERT. Register supplies in first
    // reference order, including those referenced only by a message. Only UUID
    // order within each ledger matters to load_run.
    for r in result.planned_orders() {
        order(r, &orders)?;
    }
    for r in result.planned_order_loads() {
        order_load(r, &orders)?;
    }
    for r in result.capacity_loads() {
        center_load(r)?;
    }
    for r in result.requirements() {
        if let Some(source) = &r.enables_supply {
            supplies.register(&enabled(source));
        }
        need(r, &orders, &needs, &supplies)?;
    }
    for r in result.peggings() {
        supplies.register(&r.supply);
        peg(r, &needs, &supplies, Uuid::nil())?;
    }
    for r in result.actions() {
        if let Some(source) = target(r) {
            supplies.register(&source);
        }
        message(r, &needs, &supplies, Uuid::nil())?;
    }
    for row in supplies.rows(&orders) {
        row?;
    }

    Ok(Ids {
        orders,
        needs,
        supplies,
    })
}

// Keep roots and siblings in input order. Most runs have no phantom parents.
fn parents_first(result: &Plan<'_>) -> Result<Option<Vec<usize>>, Error> {
    if result
        .requirements()
        .all(|r| r.parent_requirement_id.is_none())
    {
        return Ok(None);
    }
    let mut children = BTreeMap::<ReqId, Vec<usize>>::new();
    let mut order = Vec::with_capacity(result.requirements().len());
    for (i, row) in result.requirements().enumerate() {
        if let Some(parent) = row.parent_requirement_id {
            children.entry(parent).or_default().push(i);
        } else {
            order.push(i);
        }
    }
    let mut i = 0;
    while i < order.len() && !children.is_empty() {
        if let Some(rows) = children.remove(&result.requirement(order[i]).id) {
            order.extend(rows);
        }
        i += 1;
    }
    if !children.is_empty() {
        return Err(error::invalid_result("cycle in requirement parents"));
    }
    Ok(Some(order))
}

fn order(r: PlannedOrderView<'_>, orders: &Index<Uuid>) -> Result<Order, Error> {
    Ok(Order {
        id: orders.get(r.id.0)?,
        item_id: uuid(&r.node.item_id)?,
        site_location_id: uuid(&r.node.site_location_id)?,
        demand_pool_id: uuid(&r.node.demand_pool_id)?,
        item_source_id: uuid(r.item_source_id)?,
        order_type: r.order_type.code().into(),
        intercompany: r.intercompany,
        vendor_id: optional(r.vendor_id)?,
        src_site_location_id: optional(r.src_site_location_id)?,
        bom_id: optional(r.bom_id)?,
        bom_revision_id: optional(r.bom_revision_id)?,
        split_index: i32::try_from(r.split_index)
            .map_err(|_| error::invalid_result("split index exceeds PostgreSQL integer range"))?,
        quantity: r.quantity,
        start_qty: r.start_qty,
        parent_stock_rate: None,
        required_release_date: r.required_release_date,
        release_date: r.release_date,
        receipt_date: r.receipt_date,
        mrp_start_date: Some(r.mrp_start_date.unwrap_or(r.release_date)),
        mrp_due_date: Some(r.mrp_due_date.unwrap_or(r.available_date)),
        available_date: r.available_date,
        projected_available_date: r.projected_available_date,
        past_due: r.past_due,
        trigger_type: r.trigger_type.code().into(),
    })
}

fn order_load(r: &mrp_core::PlannedOrderLoad, orders: &Index<Uuid>) -> Result<OrderLoad, Error> {
    Ok(OrderLoad {
        planned_order_id: orders.get(r.planned_order_id.0)?,
        bom_operation_id: uuid(&r.bom_operation_id)?,
        work_center_id: uuid(&r.work_center_id)?,
        load_date: r.load_date,
        load_s: r.load_s,
    })
}

fn center_load(r: &mrp_core::CapacityLoad) -> Result<CenterLoad, Error> {
    Ok(CenterLoad {
        work_center_id: uuid(&r.work_center_id)?,
        load_date: r.load_date,
        capacity_s: r.capacity_s,
        existing_s: r.existing_s,
        load_s: r.load_s,
    })
}

fn need(
    r: RequirementView<'_>,
    orders: &Index<Uuid>,
    needs: &Index<Uuid>,
    supplies: &Supplies,
) -> Result<Need, Error> {
    let mut need = Need {
        id: needs.get(r.id.0)?,
        item_id: uuid(&r.node.item_id)?,
        site_location_id: uuid(&r.node.site_location_id)?,
        demand_pool_id: uuid(&r.node.demand_pool_id)?,
        bom_operation_line_id: r.bom_operation_line_id.map(uuid).transpose()?,
        enables_supply_id: r
            .enables_supply
            .as_ref()
            .map(|s| supplies.get(&enabled(s)))
            .transpose()?,
        parent_requirement_id: r
            .parent_requirement_id
            .map(|id| needs.get(id.0))
            .transpose()?,
        need_date: r.need_date,
        required_qty: r.required_qty,
        covered_on_time_qty: r.covered_on_time_qty,
        covered_late_qty: r.covered_late_qty,
        uncovered_qty: r.uncovered_qty,
        projected_coverage_date: r.projected_coverage_date,
        at_risk: r.at_risk,
        ..Need::default()
    };
    match &*r.demand {
        DemandRef::SalesOrderLine(k) => need.demand_sales_order_line_id = Some(uuid(k)?),
        DemandRef::SalesOrderLineRelease(k) => {
            need.demand_sales_order_line_release_id = Some(uuid(k)?)
        }
        DemandRef::Forecast(k) => need.demand_forecast_id = Some(uuid(k)?),
        DemandRef::WorkOrderOperationLine(k) => {
            need.demand_work_order_operation_line_id = Some(uuid(k)?)
        }
        DemandRef::TransferOrderLine(k) => need.demand_transfer_order_line_id = Some(uuid(k)?),
        DemandRef::FirmPlannedOrderLine(k) => {
            need.demand_firm_planned_order_line_id = Some(uuid(k)?)
        }
        DemandRef::PlannedWorkOrder(id) | DemandRef::PlannedTransferOrder(id) => {
            need.demand_planned_order_id = Some(orders.get(id.0)?);
        }
    }
    Ok(need)
}

fn peg(
    r: PeggingView<'_>,
    needs: &Index<Uuid>,
    supplies: &Supplies,
    id: Uuid,
) -> Result<Peg, Error> {
    Ok(Peg {
        id,
        requirement_id: needs.get(r.requirement_id.0)?,
        pegging_type: r.pegging_type.code().into(),
        allocation_line_id: optional(r.allocation_line_id)?,
        supply_id: supplies.get(&r.supply)?,
        effective_avail_date: r.effective_avail_date,
        supply_uncertain: r.supply_uncertain,
        pegged_qty: r.pegged_qty,
        late: r.late,
    })
}

fn message(
    r: &ActionMessage,
    needs: &Index<Uuid>,
    supplies: &Supplies,
    id: Uuid,
) -> Result<Message, Error> {
    let requirement_id = match r.target {
        ActionTarget::Requirement(id) => Some(needs.get(id.0)?),
        _ => None,
    };
    let supply_id = target(r).map(|source| supplies.get(&source)).transpose()?;
    Ok(Message {
        id,
        item_id: uuid(&r.node.item_id)?,
        site_location_id: uuid(&r.node.site_location_id)?,
        demand_pool_id: uuid(&r.node.demand_pool_id)?,
        requirement_id,
        supply_id,
        action_type: r.action_type.code().into(),
        scheduled_date: r.scheduled_date,
        suggested_date: r.suggested_date,
        scheduled_qty: r.scheduled_qty,
        suggested_qty: r.suggested_qty,
        reason: r.reason.clone(),
    })
}

/// Writes the complete output of one plan in a READ COMMITTED transaction.
///
/// [crate::run::extract_for_run] already records the snapshot metadata.
/// The result contains all remaining keys, including individual inventory IDs.
///
/// # Errors
///
/// Rejects missing or finished runs, provisional snapshot metadata, repeated
/// persistence, invalid references and quantities that cannot be stored exactly.
/// Database errors roll back all ledgers together.
pub(crate) async fn persist(
    pool: &PgPool,
    run: &RunHandle,
    result: Plan<'_>,
) -> Result<PersistSummary, Error> {
    persist_in_batches(pool, run, result, BATCH_SIZE).await
}

pub(crate) async fn persist_in_batches(
    pool: &PgPool,
    run: &RunHandle,
    mut result: Plan<'_>,
    batch_size: usize,
) -> Result<PersistSummary, Error> {
    assert!(batch_size > 0, "persistence batches must be nonempty");
    let run_id = run.run_id();
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    control::lock_running(&mut tx, run_id).await?;
    let mut stage = run.stage.lock().await;
    let (capacity, today, routes, components, stock_rates) = match &*stage {
        RunStage::Admitted | RunStage::SnapshotCommitPending => {
            return Err(error::invalid_result("run snapshot metadata is not final"));
        }
        RunStage::Persisted => return Err(error::invalid_result("run was already persisted")),
        RunStage::SnapshotRecorded {
            capacity,
            today,
            routes,
            components,
            stock_rates,
        } => (capacity.as_deref(), *today, routes, components, stock_rates),
    };
    // A retry after a successful commit would assign fresh UUIDs and silently
    // double the quantities. Check under the same run lock as the inserts.
    let populated: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM mrp_planned_order WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_supply WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_run_operation WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_run_component WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_requirement WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_action_message WHERE mrp_run_id = $1)",
    )
    .bind(run_id)
    .fetch_one(&mut *tx)
    .await?;
    if populated
        || (capacity.is_some()
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM mrp_capacity_load WHERE mrp_run_id = $1)",
            )
            .bind(run_id)
            .fetch_one(&mut *tx)
            .await?)
    {
        return Err(error::invalid_result(
            "run already contains planning output",
        ));
    }

    let Ids {
        orders,
        needs,
        supplies: supply_ids,
    } = validate_result(
        &result,
        routes,
        capacity,
        today,
        run.used.is_some_and(|s| s.period == 7),
    )?;
    let positions = parents_first(&result)?;

    let planned_orders = {
        let revisions: BTreeSet<_> = result
            .planned_orders()
            .filter_map(|r| r.bom_revision_id)
            .collect();
        let mut steps = revisions
            .iter()
            .filter_map(|id| routes.get(*id))
            .flatten()
            .cloned()
            .map(Ok)
            .collect::<Vec<_>>()
            .into_iter();
        RunOperation::insert(&mut tx, run_id, &mut steps, batch_size).await?;
        // A phantom revision appears only through its requirements. Keep the
        // whole revision even when one of its parts rounded to zero.
        let mut used = revisions
            .into_iter()
            .map(uuid)
            .collect::<Result<BTreeSet<_>, _>>()?;
        used.extend(
            result
                .requirements()
                .filter(|r| {
                    r.parent_requirement_id.is_some()
                        && matches!(*r.demand, DemandRef::PlannedWorkOrder(_))
                })
                .filter_map(|r| components.get(r.bom_operation_line_id?))
                .map(|part| part.bom_revision_id),
        );
        let mut parts = components
            .values()
            .filter(|part| used.contains(&part.bom_revision_id))
            .cloned()
            .map(Ok);
        RunComponent::insert(&mut tx, run_id, &mut parts, batch_size).await?;
        let mut rows = result.planned_orders().map(|r| {
            let rate = stock_rates.get(&r.node.item_id).copied();
            let mut row = order(r, &orders)?;
            if row.order_type == "work" {
                row.parent_stock_rate = rate.filter(|r| *r != Decimal::ONE);
            }
            Ok(row)
        });
        Order::insert(&mut tx, run_id, &mut rows, batch_size).await?
    };
    result.release(CompactPlanningResult::release_planned_orders);

    let mut rows = result
        .planned_order_loads()
        .iter()
        .map(|r| order_load(r, &orders));
    let planned_order_loads = OrderLoad::insert(&mut tx, run_id, &mut rows, batch_size).await?;
    result.release(CompactPlanningResult::release_planned_order_loads);
    let mut rows = result.capacity_loads().iter().map(center_load);
    let capacity_loads = CenterLoad::insert(&mut tx, run_id, &mut rows, batch_size).await?;
    result.release(CompactPlanningResult::release_capacity_loads);

    let supplies =
        Supply::insert(&mut tx, run_id, &mut supply_ids.rows(&orders), batch_size).await?;
    let mut rows = (0..result.requirements().len()).map(|i| {
        let pos = positions.as_ref().map_or(i, |order| order[i]);
        need(result.requirement(pos), &orders, &needs, &supply_ids)
    });
    let requirements = Need::insert(&mut tx, run_id, &mut rows, batch_size).await?;
    result.release(CompactPlanningResult::release_requirements);
    drop(positions);
    drop(orders);
    let peggings = {
        let mut rows = result
            .peggings()
            .map(|r| peg(r, &needs, &supply_ids, Uuid::now_v7()));
        Peg::insert(&mut tx, run_id, &mut rows, batch_size).await?
    };
    result.release(CompactPlanningResult::release_peggings);
    let mut rows = result
        .actions()
        .iter()
        .map(|r| message(r, &needs, &supply_ids, Uuid::now_v7()));
    let actions = Message::insert(&mut tx, run_id, &mut rows, batch_size).await?;
    drop(result);
    drop(needs);
    drop(supply_ids);
    tx.commit().await?;
    *stage = RunStage::Persisted;
    Ok(PersistSummary {
        planned_orders,
        planned_order_loads,
        capacity_loads,
        supplies,
        requirements,
        peggings,
        actions,
    })
}
