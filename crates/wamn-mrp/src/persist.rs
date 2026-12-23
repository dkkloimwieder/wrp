//! Atomic persistence of section 3.3 planning outputs and their run-local links.

mod load;

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{
    ActionMessage, ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, OrderType,
    PeggingType, PlannedOrderId, PlanningResult, ReqId, SupplyRef, SupplyType, TriggerType,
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
macro_rules! ledger {
    ($row:ident, $table:literal, $columns:tt) => {
        ledger!($row, $table, "id", $columns);
    };
    ($row:ident, $table:literal, $order:literal, { $($column:ident: $ty:ty),+ $(,)? }) => {
        #[derive(Default, sqlx::FromRow)]
        struct $row {
            $($column: $ty),+
        }

        impl $row {
            async fn insert(db: &mut PgConnection, run: Uuid, rows: Vec<Self>, batch_size: usize) -> Result<u64, Error> {
                let mut rows = rows.into_iter();
                let mut total = 0;
                while !rows.as_slice().is_empty() {
                    let count = rows.len().min(batch_size);
                    $(let mut $column = Vec::with_capacity(count);)+
                    for row in rows.by_ref().take(count) {
                        $($column.push(row.$column);)+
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
    required_release_date: NaiveDate,
    release_date: NaiveDate,
    receipt_date: NaiveDate,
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

fn uuid(key: &ExtKey) -> Result<Uuid, Error> {
    Uuid::parse_str(&key.0)
        .map_err(|_| error::invalid_result(format!("expected a UUID for external key {:?}", key.0)))
}

fn optional(key: &Option<ExtKey>) -> Result<Option<Uuid>, Error> {
    key.as_ref().map(uuid).transpose()
}

fn lookup<K: Ord + std::fmt::Debug, V: Clone>(map: &BTreeMap<K, V>, id: K) -> Result<V, Error> {
    map.get(&id)
        .cloned()
        .ok_or_else(|| error::invalid_result(format!("unknown run-local reference {id:?}")))
}

struct Ids {
    orders: BTreeMap<PlannedOrderId, Uuid>,
    needs: BTreeMap<ReqId, Uuid>,
    supplies: BTreeMap<SupplyRef, Uuid>,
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

impl Ids {
    fn supply_id(&mut self, supply: SupplyRef) -> Uuid {
        *self.supplies.entry(supply).or_insert_with(Uuid::now_v7)
    }

    fn target(&mut self, message: &ActionMessage) -> Result<(Option<Uuid>, Option<Uuid>), Error> {
        let supply = match &message.target {
            ActionTarget::ItemSitePool => return Ok((None, None)),
            ActionTarget::LotInventory(lot_id) => SupplyRef::LotInventory {
                node: message.node.clone(),
                lot_id: lot_id.clone(),
            },
            ActionTarget::Requirement(id) => return Ok((Some(lookup(&self.needs, *id)?), None)),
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
        };
        Ok((None, Some(self.supply_id(supply))))
    }

    fn supply(&self, source: &SupplyRef, id: Uuid) -> Result<Supply, Error> {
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
                row.planned_order_id = Some(lookup(&self.orders, *order)?);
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
}

fn assign<K: Ord>(keys: impl Iterator<Item = K>) -> Result<BTreeMap<K, Uuid>, Error> {
    let mut keys: Vec<_> = keys.collect();
    keys.sort_unstable();
    if keys.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(error::invalid_result("duplicate run-local ID"));
    }
    Ok(keys.into_iter().map(|key| (key, Uuid::now_v7())).collect())
}

fn check_quantity(column: &str, value: Decimal) -> Result<(), Error> {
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
    result: &PlanningResult,
    capacity: Option<&mrp_core::CapacityInput>,
) -> Result<(), Error> {
    let mut orders = BTreeMap::new();
    for order in &result.planned_orders {
        orders.insert(order.id, order);
        check_quantity("mrp_planned_order.quantity", order.quantity)?;
    }
    if let Some(input) = capacity {
        let center = |id: &ExtKey| {
            input
                .work_centers
                .get(id)
                .ok_or_else(|| error::invalid_result("unknown load work center"))
        };
        let mut remaining = BTreeMap::new();
        for order in &result.planned_orders {
            if order.order_type == OrderType::Work
                && let Some(route) = order
                    .bom_revision_id
                    .as_ref()
                    .and_then(|id| input.routes.get(id))
            {
                for op in route {
                    remaining.insert(
                        (order.id, &op.bom_operation_id, &op.work_center_id),
                        op.required_s(order.quantity)?,
                    );
                }
            }
        }
        let mut seconds = BTreeMap::new();
        for row in &result.planned_order_loads {
            let order = lookup(&orders, row.planned_order_id)?;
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
            if !center(&row.work_center_id)?.unlimited {
                let total = seconds
                    .entry((&row.work_center_id, row.load_date))
                    .or_insert(0_i64);
                *total = total
                    .checked_add(row.load_s)
                    .ok_or_else(|| error::invalid_result("daily load overflow"))?;
            }
        }
        if remaining.values().any(|&s| s != 0) {
            return Err(error::invalid_result(
                "operation load differs from required seconds",
            ));
        }
        for row in &result.capacity_loads {
            let wc = center(&row.work_center_id)?;
            if wc.unlimited || row.capacity_s != wc.on(row.load_date).bucket_s {
                return Err(error::invalid_result(
                    "daily capacity differs from the snapshot",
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
    } else if !result.planned_order_loads.is_empty()
        || !result.capacity_loads.is_empty()
        || result
            .actions
            .iter()
            .any(|m| m.action_type == ActionType::CapacityDelay)
    {
        return Err(error::invalid_result(
            "capacity output with capacity disabled",
        ));
    }
    let mut nodes = BTreeMap::new();
    for need in &result.requirements {
        check_quantity("mrp_requirement.required_qty", need.required_qty)?;
        check_quantity(
            "mrp_requirement.covered_on_time_qty",
            need.covered_on_time_qty,
        )?;
        check_quantity("mrp_requirement.covered_late_qty", need.covered_late_qty)?;
        check_quantity("mrp_requirement.uncovered_qty", need.uncovered_qty)?;
        let planned = match need.demand {
            DemandRef::PlannedWorkOrder(id) => Some((id, OrderType::Work)),
            DemandRef::PlannedTransferOrder(id) => Some((id, OrderType::Transfer)),
            _ => None,
        };
        if let Some((id, expected)) = planned
            && lookup(&orders, id)?.order_type != expected
        {
            return Err(error::invalid_result(format!(
                "demand requires a {expected:?} order at {id:?}"
            )));
        }
        nodes.insert(need.id, &need.node);
    }
    for peg in &result.peggings {
        check_quantity("mrp_pegging.pegged_qty", peg.pegged_qty)?;
        let (SupplyRef::AggregatedInventory(node) | SupplyRef::LotInventory { node, .. }) =
            &peg.supply
        else {
            continue;
        };
        if peg.pegging_type == PeggingType::Hard {
            return Err(error::invalid_result(
                "a hard stock peg requires an inventory row",
            ));
        }
        if node != lookup(&nodes, peg.requirement_id)? {
            return Err(error::invalid_result(format!(
                "free inventory node differs from requirement {:?}",
                peg.requirement_id
            )));
        }
    }
    for message in &result.actions {
        if let Some(qty) = message.scheduled_qty {
            check_quantity("mrp_action_message.scheduled_qty", qty)?;
        }
        if let Some(qty) = message.suggested_qty {
            check_quantity("mrp_action_message.suggested_qty", qty)?;
        }
    }
    Ok(())
}

// Keep roots in place and append children as we visit their parents. UUIDs
// already encode the original requirement order for load_run.
fn parents_first(needs: &mut Vec<Need>) -> Result<(), Error> {
    let mut children = BTreeMap::<Uuid, Vec<Need>>::new();
    needs.retain_mut(|row| {
        if let Some(parent) = row.parent_requirement_id {
            children
                .entry(parent)
                .or_default()
                .push(std::mem::take(row));
            false
        } else {
            true
        }
    });
    let mut i = 0;
    while i < needs.len() && !children.is_empty() {
        if let Some(rows) = children.remove(&needs[i].id) {
            needs.extend(rows);
        }
        i += 1;
    }
    // Missing parents were rejected when resolving the run-local IDs.
    if !children.is_empty() {
        return Err(error::invalid_result("cycle in requirement parents"));
    }
    Ok(())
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
    result: &PlanningResult,
) -> Result<PersistSummary, Error> {
    persist_in_batches(pool, run, result, BATCH_SIZE).await
}

pub(crate) async fn persist_in_batches(
    pool: &PgPool,
    run: &RunHandle,
    result: &PlanningResult,
    batch_size: usize,
) -> Result<PersistSummary, Error> {
    assert!(batch_size > 0, "persistence batches must be nonempty");
    let run_id = run.run_id();
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    control::lock_running(&mut tx, run_id).await?;
    let mut stage = run.stage.lock().await;
    let capacity = match &*stage {
        RunStage::Admitted | RunStage::SnapshotCommitPending => {
            return Err(error::invalid_result("run snapshot metadata is not final"));
        }
        RunStage::Persisted => return Err(error::invalid_result("run was already persisted")),
        RunStage::SnapshotRecorded { capacity } => capacity.as_ref(),
    };
    // A retry after a successful commit would assign fresh UUIDs and silently
    // double the quantities. Check under the same run lock as the inserts.
    let populated: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM mrp_planned_order WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_supply WHERE mrp_run_id = $1)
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

    validate_result(result, capacity)?;

    // Allocate both sets before resolving links or reordering requirements.
    let mut ids = Ids {
        supplies: BTreeMap::new(),
        orders: assign(result.planned_orders.iter().map(|r| r.id))?,
        needs: assign(result.requirements.iter().map(|r| r.id))?,
    };
    let mut orders = Vec::with_capacity(result.planned_orders.len());
    for r in &result.planned_orders {
        orders.push(Order {
            id: lookup(&ids.orders, r.id)?,
            item_id: uuid(&r.node.item_id)?,
            site_location_id: uuid(&r.node.site_location_id)?,
            demand_pool_id: uuid(&r.node.demand_pool_id)?,
            item_source_id: uuid(&r.item_source_id)?,
            order_type: r.order_type.code().into(),
            intercompany: r.intercompany,
            vendor_id: optional(&r.vendor_id)?,
            src_site_location_id: optional(&r.src_site_location_id)?,
            bom_id: optional(&r.bom_id)?,
            bom_revision_id: optional(&r.bom_revision_id)?,
            split_index: i32::try_from(r.split_index).map_err(|_| {
                error::invalid_result("split index exceeds PostgreSQL integer range")
            })?,
            quantity: r.quantity,
            required_release_date: r.required_release_date,
            release_date: r.release_date,
            receipt_date: r.receipt_date,
            available_date: r.available_date,
            projected_available_date: r.projected_available_date,
            past_due: r.past_due,
            trigger_type: r.trigger_type.code().into(),
        });
    }
    let planned_orders = Order::insert(&mut tx, run_id, orders, batch_size).await?;

    let (planned_order_loads, capacity_loads) = if capacity.is_some() {
        let mut detail = Vec::with_capacity(result.planned_order_loads.len());
        for r in &result.planned_order_loads {
            detail.push(OrderLoad {
                planned_order_id: lookup(&ids.orders, r.planned_order_id)?,
                bom_operation_id: uuid(&r.bom_operation_id)?,
                work_center_id: uuid(&r.work_center_id)?,
                load_date: r.load_date,
                load_s: r.load_s,
            });
        }
        let planned_order_loads = OrderLoad::insert(&mut tx, run_id, detail, batch_size).await?;
        let mut totals = Vec::with_capacity(result.capacity_loads.len());
        for r in &result.capacity_loads {
            totals.push(CenterLoad {
                work_center_id: uuid(&r.work_center_id)?,
                load_date: r.load_date,
                capacity_s: r.capacity_s,
                existing_s: r.existing_s,
                load_s: r.load_s,
            });
        }
        let capacity_loads = CenterLoad::insert(&mut tx, run_id, totals, batch_size).await?;
        (planned_order_loads, capacity_loads)
    } else {
        (0, 0)
    };

    let mut needs = Vec::with_capacity(result.requirements.len());
    for r in &result.requirements {
        let mut need = Need {
            id: lookup(&ids.needs, r.id)?,
            item_id: uuid(&r.node.item_id)?,
            site_location_id: uuid(&r.node.site_location_id)?,
            demand_pool_id: uuid(&r.node.demand_pool_id)?,
            bom_operation_line_id: optional(&r.bom_operation_line_id)?,
            enables_supply_id: r.enables_supply.as_ref().map(|s| ids.supply_id(enabled(s))),
            parent_requirement_id: r
                .parent_requirement_id
                .map(|id| lookup(&ids.needs, id))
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
        match &r.demand {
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
                need.demand_planned_order_id = Some(lookup(&ids.orders, *id)?);
            }
        }
        needs.push(need);
    }

    parents_first(&mut needs)?;

    // Pegs and actions use their deterministic PlanningResult vector positions.
    let mut pegs = Vec::with_capacity(result.peggings.len());
    for r in &result.peggings {
        pegs.push(Peg {
            id: Uuid::now_v7(),
            requirement_id: lookup(&ids.needs, r.requirement_id)?,
            pegging_type: r.pegging_type.code().into(),
            allocation_line_id: optional(&r.allocation_line_id)?,
            supply_id: ids.supply_id(r.supply.clone()),
            effective_avail_date: r.effective_avail_date,
            supply_uncertain: r.supply_uncertain,
            pegged_qty: r.pegged_qty,
            late: r.late,
        });
    }

    let mut messages = Vec::with_capacity(result.actions.len());
    for r in &result.actions {
        let (requirement_id, supply_id) = ids.target(r)?;
        messages.push(Message {
            id: Uuid::now_v7(),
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
        });
    }
    let supplies = ids
        .supplies
        .iter()
        .map(|(source, &id)| ids.supply(source, id))
        .collect::<Result<_, _>>()?;
    let supplies = Supply::insert(&mut tx, run_id, supplies, batch_size).await?;
    let requirements = Need::insert(&mut tx, run_id, needs, batch_size).await?;
    let peggings = Peg::insert(&mut tx, run_id, pegs, batch_size).await?;
    let actions = Message::insert(&mut tx, run_id, messages, batch_size).await?;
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
