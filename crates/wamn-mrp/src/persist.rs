//! Atomic persistence of section 3.3 planning outputs and their run-local links.

mod load;

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{
    ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, OrderType, PeggingType,
    PlannedOrderId, PlanningResult, ReqId, SupplyRef, SupplyType, TriggerType,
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
    /// Original and derived needs.
    pub requirements: u64,
    /// Supply assignments.
    pub peggings: u64,
    /// Planner messages.
    pub actions: u64,
}

// Use one column list for both directions. Transpose complete rows into typed
// arrays together so UNNEST never pads a shorter column with NULLs.
macro_rules! ledger {
    ($row:ident, $table:literal, { $($column:ident: $ty:ty),+ $(,)? }) => {
        #[derive(sqlx::FromRow)]
        struct $row {
            $($column: $ty),+
        }

        impl $row {
            async fn insert(db: &mut PgConnection, run: Uuid, rows: Vec<Self>) -> Result<u64, Error> {
                if rows.is_empty() {
                    return Ok(0);
                }
                let count = rows.len();
                $(let mut $column = Vec::with_capacity(count);)+
                for row in rows {
                    $($column.push(row.$column);)+
                }
                let mut sql = QueryBuilder::<Postgres>::new(concat!(
                    "INSERT INTO ", $table, " (mrp_run_id, ", stringify!($($column),+), ") SELECT "
                ));
                sql.push_bind(run).push(", * FROM UNNEST(");
                let mut args = sql.separated(", ");
                $(args.push_bind($column);)+
                let written = sql.push(")").build().execute(db).await?.rows_affected();
                if usize::try_from(written) != Ok(count) {
                    return Err(error::invalid_result(concat!("incomplete insert into ", $table)));
                }
                Ok(written)
            }

            async fn load(db: &mut PgConnection, run: Uuid) -> Result<Vec<Self>, Error> {
                Ok(sqlx::query_as(concat!(
                    "SELECT ", stringify!($($column),+), " FROM ", $table,
                    " WHERE mrp_run_id = $1 ORDER BY id"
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

ledger!(Need, "mrp_requirement", {
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    demand_type: String,
    demand_id: Uuid,
    bom_operation_line_id: Option<Uuid>,
    enables_supply_type: Option<String>,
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
    supply_type: String,
    supply_id: Option<Uuid>,
    supply_inventory_id: Option<String>,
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
    target_type: String,
    target_id: Option<Uuid>,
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
    ReviewDisplacedReceipt => "review_displaced_receipt",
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

fn lookup<K: Ord + std::fmt::Debug, V: Copy>(map: &BTreeMap<K, V>, id: K) -> Result<V, Error> {
    map.get(&id)
        .copied()
        .ok_or_else(|| error::invalid_result(format!("unknown run-local reference {id:?}")))
}

struct Ids {
    orders: BTreeMap<PlannedOrderId, Uuid>,
    needs: BTreeMap<ReqId, Uuid>,
}

impl Ids {
    fn demand(&self, demand: &DemandRef) -> Result<(&'static str, Uuid), Error> {
        Ok(match demand {
            DemandRef::SalesOrderLine(k) => ("sales_order_line", uuid(k)?),
            DemandRef::SalesOrderLineRelease(k) => ("sales_order_line_release", uuid(k)?),
            DemandRef::Forecast(k) => ("forecast", uuid(k)?),
            DemandRef::WorkOrderOperationLine(k) => ("work_order_operation_line", uuid(k)?),
            DemandRef::TransferOrderLine(k) => ("transfer_order_line", uuid(k)?),
            DemandRef::FirmPlannedOrderLine(k) => ("firm_planned_order_line", uuid(k)?),
            DemandRef::PlannedWorkOrder(id) => ("planned_work_order", lookup(&self.orders, *id)?),
            DemandRef::PlannedTransferOrder(id) => {
                ("planned_transfer_order", lookup(&self.orders, *id)?)
            }
        })
    }

    fn enabled(&self, supply: &EnabledSupply) -> Result<(&'static str, Uuid), Error> {
        Ok(match supply {
            EnabledSupply::WorkOrder(k) => ("work_order", uuid(k)?),
            EnabledSupply::TransferAwaitingDispatch(k) => ("transfer_awaiting_dispatch", uuid(k)?),
            EnabledSupply::FirmPlannedOrder(k) => ("firm_planned_order", uuid(k)?),
            EnabledSupply::PlannedOrder(id) => ("planned_order", lookup(&self.orders, *id)?),
        })
    }

    fn target(&self, target: &ActionTarget) -> Result<(&'static str, Option<Uuid>), Error> {
        let (target_type, id) = match target {
            ActionTarget::Node => return Ok(("node", None)),
            ActionTarget::Requirement(id) => ("requirement", lookup(&self.needs, *id)?),
            ActionTarget::PurchaseOrderLine(k) => ("purchase_order_line", uuid(k)?),
            ActionTarget::PurchaseOrderLineRelease(k) => ("purchase_order_line_release", uuid(k)?),
            ActionTarget::WorkOrder(k) => ("work_order", uuid(k)?),
            ActionTarget::TransferOrderLine(k) => ("transfer_order_line", uuid(k)?),
            ActionTarget::FirmPlannedOrder(k) => ("firm_planned_order", uuid(k)?),
            ActionTarget::PlannedOrder(id) => ("planned_order", lookup(&self.orders, *id)?),
        };
        Ok((target_type, Some(id)))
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
fn validate_result(result: &PlanningResult) -> Result<(), Error> {
    for order in &result.planned_orders {
        check_quantity("mrp_planned_order.quantity", order.quantity)?;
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
        nodes.insert(need.id, &need.node);
    }
    for peg in &result.peggings {
        check_quantity("mrp_pegging.pegged_qty", peg.pegged_qty)?;
        // Free stock has no separate ledger key. Read-back uses the requirement node.
        if let SupplyRef::AggregatedInventory(node) = &peg.supply
            && node != lookup(&nodes, peg.requirement_id)?
        {
            return Err(error::invalid_result(format!(
                "aggregated inventory node differs from requirement {:?}",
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

/// Writes the complete output of one plan in a READ COMMITTED transaction.
///
/// [crate::run::extract_for_run] already records the snapshot metadata.
/// The result contains all remaining keys, including individual inventory IDs.
///
/// # Errors
///
/// Rejects missing or finished runs, provisional snapshot metadata, repeated
/// persistence, invalid references and quantities that cannot be stored exactly.
/// Database errors roll back all four ledgers together.
pub(crate) async fn persist(
    pool: &PgPool,
    run: &RunHandle,
    result: &PlanningResult,
) -> Result<PersistSummary, Error> {
    let run_id = run.run_id();
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    control::lock_running(&mut tx, run_id).await?;
    let mut stage = run.stage.lock().await;
    match *stage {
        RunStage::Admitted | RunStage::SnapshotCommitPending => {
            return Err(error::invalid_result("run snapshot metadata is not final"));
        }
        RunStage::Persisted => return Err(error::invalid_result("run was already persisted")),
        RunStage::SnapshotRecorded => {}
    }
    // A retry after a successful commit would assign fresh UUIDs and silently
    // double the quantities. Check under the same run lock as the inserts.
    let populated: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM mrp_planned_order WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_requirement WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_action_message WHERE mrp_run_id = $1)",
    )
    .bind(run_id)
    .fetch_one(&mut *tx)
    .await?;
    if populated {
        return Err(error::invalid_result(
            "run already contains planning output",
        ));
    }

    validate_result(result)?;

    // Allocate both sets before resolving any links. A parent requirement
    // may follow its child, so insert all requirements in the same statement.
    let ids = Ids {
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
    let planned_orders = Order::insert(&mut tx, run_id, orders).await?;

    let mut needs = Vec::with_capacity(result.requirements.len());
    for r in &result.requirements {
        let (demand_type, demand_id) = ids.demand(&r.demand)?;
        let enabled = r
            .enables_supply
            .as_ref()
            .map(|s| ids.enabled(s))
            .transpose()?;
        needs.push(Need {
            id: lookup(&ids.needs, r.id)?,
            item_id: uuid(&r.node.item_id)?,
            site_location_id: uuid(&r.node.site_location_id)?,
            demand_pool_id: uuid(&r.node.demand_pool_id)?,
            demand_type: demand_type.into(),
            demand_id,
            bom_operation_line_id: optional(&r.bom_operation_line_id)?,
            enables_supply_type: enabled.map(|(supply_type, _)| supply_type.into()),
            enables_supply_id: enabled.map(|(_, id)| id),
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
        });
    }
    let requirements = Need::insert(&mut tx, run_id, needs).await?;

    // Pegs and actions use their deterministic PlanningResult vector positions.
    let mut pegs = Vec::with_capacity(result.peggings.len());
    for r in &result.peggings {
        let (supply_type, supply_id, supply_inventory_id) = match &r.supply {
            SupplyRef::AggregatedInventory(_) => (SupplyType::Inventory, None, None),
            SupplyRef::HardInventory { inventory_id } => {
                (SupplyType::Inventory, None, Some(inventory_id.0.clone()))
            }
            SupplyRef::Planned(id) => (
                SupplyType::PlannedOrder,
                Some(lookup(&ids.orders, *id)?),
                None,
            ),
            SupplyRef::External {
                supply_type: SupplyType::Inventory | SupplyType::PlannedOrder,
                ..
            } => {
                return Err(error::invalid_result(
                    "inventory and planned orders are not external orders",
                ));
            }
            SupplyRef::External { supply_type, id } => (*supply_type, Some(uuid(id)?), None),
        };
        pegs.push(Peg {
            id: Uuid::now_v7(),
            requirement_id: lookup(&ids.needs, r.requirement_id)?,
            pegging_type: r.pegging_type.code().into(),
            allocation_line_id: optional(&r.allocation_line_id)?,
            supply_type: supply_type.code().into(),
            supply_id,
            supply_inventory_id,
            effective_avail_date: r.effective_avail_date,
            supply_uncertain: r.supply_uncertain,
            pegged_qty: r.pegged_qty,
            late: r.late,
        });
    }
    let peggings = Peg::insert(&mut tx, run_id, pegs).await?;

    let mut messages = Vec::with_capacity(result.actions.len());
    for r in &result.actions {
        let (target_type, target_id) = ids.target(&r.target)?;
        messages.push(Message {
            id: Uuid::now_v7(),
            item_id: uuid(&r.node.item_id)?,
            site_location_id: uuid(&r.node.site_location_id)?,
            demand_pool_id: uuid(&r.node.demand_pool_id)?,
            target_type: target_type.into(),
            target_id,
            action_type: r.action_type.code().into(),
            scheduled_date: r.scheduled_date,
            suggested_date: r.suggested_date,
            scheduled_qty: r.scheduled_qty,
            suggested_qty: r.suggested_qty,
            reason: r.reason.clone(),
        });
    }
    let actions = Message::insert(&mut tx, run_id, messages).await?;
    tx.commit().await?;
    *stage = RunStage::Persisted;
    Ok(PersistSummary {
        planned_orders,
        requirements,
        peggings,
        actions,
    })
}
