//! Compare result rows by business content, retaining multiplicity and lineage.

use std::{collections::BTreeMap, sync::Arc};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::{
    ActionMessage, ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, OrderType, Pegging,
    PeggingType, PlannedOrder, PlannedOrderId, PlanningResult, PoolNodeKey, ReqId, Requirement,
    SupplyRef, SupplyType, TriggerType,
};

/// Sorted ledger rows with run-local references replaced by their business content.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NormalizedResult {
    planned_orders: Vec<Arc<Order>>,
    requirements: Vec<Arc<Need>>,
    peggings: Vec<Peg>,
    actions: Vec<Message>,
    loads: Vec<(Arc<Order>, OperationLoad)>,
    totals: Vec<crate::CapacityLoad>,
}

// Share descriptions across all references to a lot or need. Arc orders and
// compares by value, including when the two runs share no allocations.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Order {
    node: PoolNodeKey,
    item_source_id: ExtKey,
    order_type: OrderType,
    intercompany: bool,
    vendor_id: Option<ExtKey>,
    src_site_location_id: Option<ExtKey>,
    bom_id: Option<ExtKey>,
    bom_revision_id: Option<ExtKey>,
    split_index: u32,
    quantity: Decimal,
    start_qty: Decimal,
    required_release_date: NaiveDate,
    release_date: NaiveDate,
    receipt_date: NaiveDate,
    available_date: NaiveDate,
    projected_available_date: Option<NaiveDate>,
    past_due: bool,
    trigger_type: TriggerType,
    occurrence: usize,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Reference {
    ItemSitePool,
    SalesOrderLine(ExtKey),
    SalesOrderLineRelease(ExtKey),
    Forecast(ExtKey),
    WorkOrderOperationLine(ExtKey),
    TransferOrderLine(ExtKey),
    FirmPlannedOrderLine(ExtKey),
    PlannedWorkOrder(Arc<Order>),
    PlannedTransferOrder(Arc<Order>),
    AggregatedInventory(PoolNodeKey),
    LotInventory(PoolNodeKey, ExtKey),
    HardInventory(ExtKey),
    External(SupplyType, ExtKey),
    PlannedOrder(Arc<Order>),
    Requirement(Arc<Need>),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Need {
    node: PoolNodeKey,
    demand: Reference,
    bom_operation_line_id: Option<ExtKey>,
    enables_supply: Option<Reference>,
    parent: Option<Arc<Need>>,
    need_date: NaiveDate,
    required_qty: Decimal,
    covered_on_time_qty: Decimal,
    covered_late_qty: Decimal,
    uncovered_qty: Decimal,
    projected_coverage_date: Option<NaiveDate>,
    at_risk: bool,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Peg {
    requirement: Arc<Need>,
    pegging_type: PeggingType,
    allocation_line_id: Option<ExtKey>,
    supply: Reference,
    effective_avail_date: Option<NaiveDate>,
    supply_uncertain: bool,
    pegged_qty: Decimal,
    late: bool,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Message {
    node: PoolNodeKey,
    target: Reference,
    action_type: ActionType,
    scheduled_date: Option<NaiveDate>,
    suggested_date: Option<NaiveDate>,
    scheduled_qty: Option<Decimal>,
    suggested_qty: Option<Decimal>,
    reason: String,
}

fn sorted<T: Ord>(rows: impl Iterator<Item = T>) -> Vec<T> {
    let mut rows: Vec<_> = rows.collect();
    rows.sort_unstable();
    rows
}

type Orders = BTreeMap<PlannedOrderId, Arc<Order>>;
type Needs = BTreeMap<ReqId, Arc<Need>>;

fn describe_orders(rows: &[PlannedOrder]) -> Orders {
    let orders: Orders = rows
        .iter()
        .map(|row| {
            (
                row.id,
                Arc::new(Order {
                    node: row.node.clone(),
                    item_source_id: row.item_source_id.clone(),
                    order_type: row.order_type,
                    intercompany: row.intercompany,
                    vendor_id: row.vendor_id.clone(),
                    src_site_location_id: row.src_site_location_id.clone(),
                    bom_id: row.bom_id.clone(),
                    bom_revision_id: row.bom_revision_id.clone(),
                    split_index: row.split_index,
                    quantity: row.quantity,
                    start_qty: row.start_qty,
                    required_release_date: row.required_release_date,
                    release_date: row.release_date,
                    receipt_date: row.receipt_date,
                    available_date: row.available_date,
                    projected_available_date: row.projected_available_date,
                    past_due: row.past_due,
                    trigger_type: row.trigger_type,
                    occurrence: 0,
                }),
            )
        })
        .collect();
    assert_eq!(
        orders.len(),
        rows.len(),
        "duplicate planned order ID in planning result"
    );

    orders
}

fn describe_need(row: &Requirement, parent: Option<Arc<Need>>, orders: &Orders) -> Need {
    let demand = match &row.demand {
        DemandRef::SalesOrderLine(id) => Reference::SalesOrderLine(id.clone()),
        DemandRef::SalesOrderLineRelease(id) => Reference::SalesOrderLineRelease(id.clone()),
        DemandRef::Forecast(id) => Reference::Forecast(id.clone()),
        DemandRef::WorkOrderOperationLine(id) => Reference::WorkOrderOperationLine(id.clone()),
        DemandRef::TransferOrderLine(id) => Reference::TransferOrderLine(id.clone()),
        DemandRef::FirmPlannedOrderLine(id) => Reference::FirmPlannedOrderLine(id.clone()),
        DemandRef::PlannedWorkOrder(id) => Reference::PlannedWorkOrder(orders[id].clone()),
        DemandRef::PlannedTransferOrder(id) => Reference::PlannedTransferOrder(orders[id].clone()),
    };
    let enables_supply = row.enables_supply.as_ref().map(|s| match s {
        EnabledSupply::WorkOrder(id) => Reference::External(SupplyType::WorkOrder, id.clone()),
        EnabledSupply::TransferAwaitingDispatch(id) => {
            Reference::External(SupplyType::TransferAwaitingDispatch, id.clone())
        }
        EnabledSupply::FirmPlannedOrder(id) => {
            Reference::External(SupplyType::FirmPlannedOrder, id.clone())
        }
        EnabledSupply::PlannedOrder(id) => Reference::PlannedOrder(orders[id].clone()),
    });
    Need {
        node: row.node.clone(),
        demand,
        bom_operation_line_id: row.bom_operation_line_id.clone(),
        enables_supply,
        parent,
        need_date: row.need_date,
        required_qty: row.required_qty,
        covered_on_time_qty: row.covered_on_time_qty,
        covered_late_qty: row.covered_late_qty,
        uncovered_qty: row.uncovered_qty,
        projected_coverage_date: row.projected_coverage_date,
        at_risk: row.at_risk,
    }
}

fn describe_requirements(rows: &[Requirement], orders: &Orders) -> Needs {
    let mut needs = Needs::new();
    let mut pending: BTreeMap<_, _> = rows.iter().map(|r| (r.id, r)).collect();
    assert_eq!(
        pending.len(),
        rows.len(),
        "duplicate requirement ID in planning result"
    );

    // Walk up to an already resolved ancestor, then describe parents before children.
    while let Some((_, row)) = pending.pop_first() {
        let mut lineage = vec![row];
        let mut next = row.parent_requirement_id;
        while let Some(id) = next {
            if needs.contains_key(&id) {
                break;
            }
            let Some(parent) = pending.remove(&id) else {
                unreachable!("missing or cyclic parent requirement {id:?}")
            };
            lineage.push(parent);
            next = parent.parent_requirement_id;
        }
        for row in lineage.into_iter().rev() {
            let parent = row.parent_requirement_id.map(|id| needs[&id].clone());
            needs.insert(row.id, Arc::new(describe_need(row, parent, orders)));
        }
    }
    needs
}

fn describe_peg(row: &Pegging, orders: &Orders, needs: &Needs) -> Peg {
    Peg {
        requirement: needs[&row.requirement_id].clone(),
        pegging_type: row.pegging_type,
        allocation_line_id: row.allocation_line_id.clone(),
        supply: match &row.supply {
            SupplyRef::AggregatedInventory(node) => Reference::AggregatedInventory(node.clone()),
            SupplyRef::LotInventory { node, lot_id } => {
                Reference::LotInventory(node.clone(), lot_id.clone())
            }
            SupplyRef::HardInventory { inventory_id } => {
                Reference::HardInventory(inventory_id.clone())
            }
            SupplyRef::External { supply_type, id } => {
                Reference::External(*supply_type, id.clone())
            }
            SupplyRef::Planned(id) => Reference::PlannedOrder(orders[id].clone()),
        },
        effective_avail_date: row.effective_avail_date,
        supply_uncertain: row.supply_uncertain,
        pegged_qty: row.pegged_qty,
        late: row.late,
    }
}

fn describe_action(row: &ActionMessage, orders: &Orders, needs: &Needs) -> Message {
    Message {
        node: row.node.clone(),
        target: match &row.target {
            ActionTarget::ItemSitePool => Reference::ItemSitePool,
            ActionTarget::LotInventory(id) => Reference::LotInventory(row.node.clone(), id.clone()),
            ActionTarget::Requirement(id) => Reference::Requirement(needs[id].clone()),
            ActionTarget::PurchaseOrderLine(id) => {
                Reference::External(SupplyType::PurchaseOrderLine, id.clone())
            }
            ActionTarget::PurchaseOrderLineRelease(id) => {
                Reference::External(SupplyType::PurchaseOrderLineRelease, id.clone())
            }
            ActionTarget::WorkOrder(id) => Reference::External(SupplyType::WorkOrder, id.clone()),
            ActionTarget::TransferInTransit(id) => {
                Reference::External(SupplyType::TransferInTransit, id.clone())
            }
            ActionTarget::TransferAwaitingDispatch(id) => {
                Reference::External(SupplyType::TransferAwaitingDispatch, id.clone())
            }
            ActionTarget::FirmPlannedOrder(id) => {
                Reference::External(SupplyType::FirmPlannedOrder, id.clone())
            }
            ActionTarget::PlannedOrder(id) => Reference::PlannedOrder(orders[id].clone()),
        },
        action_type: row.action_type,
        scheduled_date: row.scheduled_date,
        suggested_date: row.suggested_date,
        scheduled_qty: row.scheduled_qty,
        suggested_qty: row.suggested_qty,
        reason: row.reason.clone(),
    }
}

type OperationLoad = (ExtKey, ExtKey, NaiveDate, i64);

fn load(row: &crate::PlannedOrderLoad) -> OperationLoad {
    (
        row.bom_operation_id.clone(),
        row.work_center_id.clone(),
        row.load_date,
        row.load_s,
    )
}

fn ledger(result: &PlanningResult, orders: &Orders) -> NormalizedResult {
    let needs = describe_requirements(&result.requirements, orders);
    let peggings = sorted(
        result
            .peggings
            .iter()
            .map(|row| describe_peg(row, orders, &needs)),
    );
    let actions = sorted(
        result
            .actions
            .iter()
            .map(|row| describe_action(row, orders, &needs)),
    );

    NormalizedResult {
        loads: sorted(
            result
                .planned_order_loads
                .iter()
                .map(|r| (orders[&r.planned_order_id].clone(), load(r))),
        ),
        totals: sorted(result.capacity_loads.iter().cloned()),
        planned_orders: sorted(orders.values().cloned()),
        requirements: sorted(needs.into_values()),
        peggings,
        actions,
    }
}

// Compare the roles of otherwise identical lots before assigning occurrence
// numbers. All references in these keys use the previous pass's descriptions.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Link {
    Demand(Arc<Need>),
    Enables(Arc<Need>),
    Peg(Peg),
    InputPeg(Peg),
    Load(OperationLoad),
    ActionMessage(Message),
}

fn planned_order_links(
    result: &PlanningResult,
    orders: &Orders,
) -> BTreeMap<PlannedOrderId, Vec<Link>> {
    let needs = describe_requirements(&result.requirements, orders);
    let mut links = BTreeMap::<_, Vec<_>>::new();
    let mut consumers = BTreeMap::new();
    for row in &result.requirements {
        if let DemandRef::PlannedWorkOrder(id) | DemandRef::PlannedTransferOrder(id) = row.demand {
            links
                .entry(id)
                .or_default()
                .push(Link::Demand(needs[&row.id].clone()));
        }
        if let Some(EnabledSupply::PlannedOrder(id)) = row.enables_supply {
            consumers.insert(row.id, id);
            links
                .entry(id)
                .or_default()
                .push(Link::Enables(needs[&row.id].clone()));
        }
    }
    for row in &result.peggings {
        if let SupplyRef::Planned(id) = row.supply {
            links
                .entry(id)
                .or_default()
                .push(Link::Peg(describe_peg(row, orders, &needs)));
        }
        if let Some(&id) = consumers.get(&row.requirement_id) {
            links
                .entry(id)
                .or_default()
                .push(Link::InputPeg(describe_peg(row, orders, &needs)));
        }
    }
    for row in &result.actions {
        if let ActionTarget::PlannedOrder(id) = row.target {
            links
                .entry(id)
                .or_default()
                .push(Link::ActionMessage(describe_action(row, orders, &needs)));
        }
    }
    for row in &result.planned_order_loads {
        links
            .entry(row.planned_order_id)
            .or_default()
            .push(Link::Load(load(row)));
    }
    for rows in links.values_mut() {
        rows.sort_unstable();
    }
    links
}

fn set_occurrence(orders: &mut Orders, id: PlannedOrderId, number: usize) {
    let Some(order) = orders.get_mut(&id) else {
        unreachable!("cannot number missing planned order {id:?}")
    };
    Arc::make_mut(order).occurrence = number;
}

// Each group owns a consecutive range of occurrence numbers. Splitting
// one group can distinguish the customers or inputs of another group.
fn number_lots(
    result: &PlanningResult,
    mut orders: Orders,
    mut groups: Vec<Vec<PlannedOrderId>>,
) -> NormalizedResult {
    while !groups.is_empty() {
        let links = planned_order_links(result, &orders);
        let mut ties = Vec::new();
        let mut split = false;
        for mut group in groups {
            let mut rank = orders[&group[0]].occurrence;
            group.sort_unstable_by_key(|id| links.get(id));
            for tied in group.chunk_by(|a, b| links.get(a) == links.get(b)) {
                split |= tied.len() < group.len();
                for &id in tied {
                    set_occurrence(&mut orders, id, rank);
                }
                rank += tied.len();
                if tied.len() > 1 {
                    ties.push(tied.to_vec());
                }
            }
        }
        groups = ties;
        if !split {
            break;
        }
    }

    if groups.is_empty() {
        return ledger(result, &orders);
    }

    // Equal direct links can hide different connections further down a BOM.
    // An arbitrary numbering is safe only if every swap leaves the full ledger
    // unchanged. Swaps with the first lot generate every permutation of a tie.
    let mut numbered = orders.clone();
    for group in &groups {
        let start = orders[&group[0]].occurrence;
        for (offset, id) in group.iter().enumerate() {
            set_occurrence(&mut numbered, *id, start + offset);
        }
    }
    let candidate = ledger(result, &numbered);
    for (index, group) in groups.iter().enumerate() {
        let first = group[0];
        for &other in &group[1..] {
            let mut swapped = numbered.clone();
            swapped.insert(first, numbered[&other].clone());
            swapped.insert(other, numbered[&first].clone());
            if ledger(result, &swapped) != candidate {
                // Try each distinct choice for the last position and retain
                // the least complete ledger, never a run-local tie breaker.
                let last = orders[&first].occurrence + group.len() - 1;
                let best = group
                    .iter()
                    .map(|&id| {
                        let mut branch = orders.clone();
                        set_occurrence(&mut branch, id, last);
                        let mut remaining = groups.clone();
                        remaining[index].retain(|&member| member != id);
                        number_lots(result, branch, remaining)
                    })
                    .min();
                let Some(best) = best else {
                    unreachable!("a planned order tie must contain at least two lots")
                };
                return best;
            }
        }
    }
    candidate
}

/// Describes a result independently of row order and run-local numbering.
///
/// Identical planned orders get canonical occurrence numbers from their links.
/// External business keys, repeated rows and cyclic supply dependencies are retained.
///
/// # Panics
/// Panics for duplicate or dangling local IDs or cyclic parent lineage.
pub fn normalize(result: &PlanningResult) -> NormalizedResult {
    let orders = describe_orders(&result.planned_orders);
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (&id, order) in &orders {
        groups.entry(order).or_default().push(id);
    }
    let duplicates = groups
        .into_values()
        .filter(|group| group.len() > 1)
        .collect();
    number_lots(result, orders, duplicates)
}
