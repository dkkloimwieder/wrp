//! Parent-first netting of the pools in a validated sourcing graph.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;

use crate::{
    BomComponentLine, CompactPlanningResult, DemandRef, EnabledSupply, ExtKey, ItemPlanningPolicy,
    ItemSource, LotSizingRule, PlanError, PlannedOrderId, PlanningMethod, PlanningResult,
    PlanningSnapshot, PoolNodeKey, ReqId, Requirement, SafetyStockPolicy, SourceType,
    SupplyOccurrence, SupplyRef,
    capacity::Bookings,
    compact::{Order, Peg, Row},
    error,
    graph::{self, SourcingGraph},
    pages::Pages,
    qty,
    schedule::CalendarIndex,
    sourcing::{choose, sources_for},
};

mod actions;
mod dated;
mod early;
mod explode;
mod forecast;
mod hard;
mod hold;
mod lineage;
mod moved;
mod phantom;
mod places;
mod soft;
mod state;

pub(crate) use actions::{past_due_message, receipt_target};
pub(crate) use lineage::Lineage;
pub(crate) use places::LotPlan;
pub(crate) use state::{is_overdue, physical_date, receipt_timing};

/// Run-local output and the pools still waiting for their parents to finish.
#[derive(Debug)]
struct PlanState<'a> {
    parents: Option<dated::Parents>,
    with_capacity: bool,
    // Hours of existing orders, only with capacity.
    existing: Option<Bookings>,
    snapshot_date: NaiveDate,
    calc_horizon_date: NaiveDate,
    pending: state::PendingNodes<'a>,
    #[cfg(feature = "test-util")]
    trace: Option<(PoolNodeKey, &'a mut String)>,
    #[cfg(feature = "test-util")]
    cutoffs: Option<&'a mut BTreeMap<ReqId, NaiveDate>>,
    retained_orders: BTreeSet<EnabledSupply>,
    // Latest releases of open orders without the hours of other work.
    plan_releases: BTreeMap<EnabledSupply, NaiveDate>,
    kept_firm_orders: BTreeSet<ExtKey>,
    // Owned requirements, orders and pegs live only for the active pool.
    result: PlanningResult,
    // Places of the active pool's orders, and the business keys of its requirements.
    places: Vec<places::Place>,
    keys: Vec<Lineage<'a>>,
    // Values of all lots, and pairs of a planned parent and the lot of its part.
    lots: Vec<LotPlan>,
    links: Vec<(PlannedOrderId, PlannedOrderId)>,
    completed: Pages<Row<'a>>,
    requirement_keys: Pages<Lineage<'a>>,
    rows: PlanRows,
}

/// Reserve rows once, including dependent requirements waiting in child pools.
#[derive(Debug)]
struct PlanRows {
    limit: Option<i64>,
    remaining: usize,
    next_requirement: ReqId,
    next_order: PlannedOrderId,
}

impl PlanRows {
    fn reserve(&mut self, count: usize) -> Result<(), PlanError> {
        if let Some(limit) = self.limit {
            self.remaining = self
                .remaining
                .checked_sub(count)
                .ok_or_else(|| error::plan_row_limit_exceeded(limit))?;
        }
        Ok(())
    }
}

/// Item and site lookups shared by netting and explosion.
#[derive(Debug)]
struct Catalog<'a> {
    policies: BTreeMap<(&'a ExtKey, &'a ExtKey), &'a ItemPlanningPolicy>,
    sources: BTreeMap<(&'a ExtKey, &'a ExtKey), Vec<&'a ItemSource>>,
    components: BTreeMap<&'a ExtKey, Vec<&'a BomComponentLine>>,
    common_pool_id: &'a ExtKey,
    /// Only a simulation has a history.
    simulated: bool,
}

impl<'a> Catalog<'a> {
    fn new(snapshot: &'a PlanningSnapshot) -> Self {
        let policies: BTreeMap<_, _> = snapshot
            .policies
            .iter()
            .map(|p| ((&p.item_id, &p.site_location_id), p))
            .collect();
        let mut sources = BTreeMap::<_, Vec<_>>::new();
        for source in &snapshot.sources {
            if source.active && graph::intersects_horizon(source, snapshot) {
                let key = (&source.item_id, &source.site_location_id);
                if source.source_type != SourceType::Make
                    && policies.get(&key).is_some_and(|p| p.phantom)
                {
                    continue;
                }
                sources.entry(key).or_default().push(source);
            }
        }
        let components = snapshot
            .boms
            .iter()
            .map(|revision| {
                let mut lines: Vec<_> = revision.components.iter().collect();
                lines.sort_unstable_by_key(|line| {
                    (
                        &line.durable_key,
                        &line.bom_operation_line_id,
                        &line.component_item_id,
                        line.quantity_per_unit,
                        line.comp_rate,
                        line.scrap_allowance_rate,
                    )
                });
                (&revision.id, lines)
            })
            .collect();
        Self {
            policies,
            sources,
            components,
            common_pool_id: &snapshot.common_pool_id,
            simulated: snapshot.history.is_some() || !snapshot.netting.present(),
        }
    }
}

/// Business ordering and residual balances needed to project actual availability.
#[derive(Debug)]
pub(crate) struct ProjectionInputs<'a> {
    pub(crate) receipts: Vec<UnassignedReceipt<'a>>,
    pub(crate) requirement_keys: Pages<Lineage<'a>>,
    pub(crate) safety_floors: Vec<SafetyFloor>,
    /// Firm orders that cover a need too late, because only hours moved this need.
    pub(crate) kept_firm_orders: BTreeSet<ExtKey>,
    /// Hours of existing orders, only with capacity.
    pub(crate) existing: Option<Bookings>,
    /// One row for each planned lot.
    pub(crate) lots: Vec<LotPlan>,
    /// Pairs of a planned parent and the lot that covers one of its parts.
    pub(crate) links: Vec<(PlannedOrderId, PlannedOrderId)>,
    /// Places in the messages for lots whose dates come later.
    pub(crate) lot_messages: Vec<LotMessages>,
}

/// Position for the messages about the release and the delay of the lots of one pool.
#[derive(Debug)]
pub(crate) struct LotMessages {
    pub(crate) action: usize,
    /// First receipt in [ProjectionInputs::receipts] that belongs to this pool.
    pub(crate) receipt: usize,
    pub(crate) orders: Range<usize>,
}

/// Free receipt balance at the end of netting, before its dependencies settle.
#[derive(Debug)]
pub(crate) struct UnassignedReceipt<'a> {
    pub(crate) receipt: &'a SupplyOccurrence,
    pub(crate) quantity: Decimal,
    pub(crate) scheduled_date: Option<NaiveDate>,
    pub(crate) uncertain: bool,
    /// The original date is over. MRP proposes no change of such an order.
    pub(crate) overdue: bool,
    /// Position after past-due releases and before lot expiries in this pool.
    pub(crate) after_actions: usize,
}

/// Common pool thresholds and balances for projection after netting.
///
/// Hard shortages use safety stock alone. Receipt advice uses the higher
/// of safety stock and the reorder level, even when safety stock is zero.
#[derive(Debug)]
pub(crate) struct SafetyFloor {
    pub(crate) node: PoolNodeKey,
    pub(crate) policy: SafetyStockPolicy,
    pub(crate) safety_stock_qty: Decimal,
    pub(crate) protected_qty: Decimal,
    pub(crate) requirements: Range<usize>,
    pub(crate) unassigned: Vec<(SupplyRef, Decimal)>,
    /// Free units beyond the calculation horizon that support the floor.
    pub(crate) distant: BTreeMap<SupplyRef, Decimal>,
    /// Unused lot quantities by last usable day, including lots removed from the queue.
    pub(crate) expiring: Vec<(NaiveDate, Decimal)>,
}

// Receipt advice protects the order level even when no reorder was triggered.
fn protected_qty(
    policy: &ItemPlanningPolicy,
    sources: &[&ItemSource],
    snapshot: &PlanningSnapshot,
) -> Result<Decimal, PlanError> {
    if policy.planning_method != PlanningMethod::Rop {
        return Ok(policy.safety_stock_qty);
    }
    let level = match (
        policy.lot_sizing_rule,
        policy.reorder_point_qty,
        policy.fixed_order_qty,
        policy.max_stock_qty,
    ) {
        (LotSizingRule::Foq, Some(point), Some(fixed), _) => {
            qty::checked_add(point, fixed_batch(fixed, sources, snapshot)?)?
        }
        (LotSizingRule::MinMax, _, _, Some(max)) => max,
        _ => return Err(error::invalid_snapshot("reorder level", &policy.item_id)),
    };
    Ok(level.max(policy.safety_stock_qty))
}

// Dates decide between sources of equal priority, so protect the largest batch.
// An item on engineering hold can have no source at all.
fn fixed_batch(
    fixed: Decimal,
    sources: &[&ItemSource],
    snapshot: &PlanningSnapshot,
) -> Result<Decimal, PlanError> {
    let (_, sources) = sources_for(sources, snapshot.snapshot_date, snapshot);
    let preferred = sources.iter().map(|source| source.priority).min();
    let mut largest = None;
    for source in sources.iter().filter(|s| Some(s.priority) == preferred) {
        largest = largest.max(Some(source.good_units(fixed)?));
    }
    Ok(largest.unwrap_or(fixed))
}

/// Nets a validated snapshot in graph order, then pool order within each node.
pub(crate) fn run<'a>(
    snapshot: &'a PlanningSnapshot,
    graph: &SourcingGraph,
    calendars: &CalendarIndex<'_>,
) -> Result<(CompactPlanningResult<'a>, ProjectionInputs<'a>), PlanError> {
    net_pools(
        snapshot,
        graph,
        calendars,
        PlanState::new(snapshot, graph, calendars)?,
    )
}

/// Prints the daily balance of one pool.
///
/// # Errors
/// Returns validation and netting errors.
#[cfg(feature = "test-util")]
pub fn day_table(snapshot: &PlanningSnapshot, node: &PoolNodeKey) -> Result<String, PlanError> {
    let (calendars, graph) = crate::validate::prepare(snapshot)?;
    let mut text = String::from("day need supply before lots allowed after\n");
    let mut plan = PlanState::new(snapshot, &graph, &calendars)?;
    plan.trace = Some((node.clone(), &mut text));
    net_pools(snapshot, &graph, &calendars, plan)?;
    Ok(text)
}

/// Record the free receipt cutoff for each requirement in a shortage group.
///
/// # Errors
/// Returns the same validation and netting errors as the planner.
#[cfg(feature = "test-util")]
pub fn group_cutoffs(snapshot: &PlanningSnapshot) -> Result<BTreeMap<ReqId, NaiveDate>, PlanError> {
    let (calendars, graph) = crate::validate::prepare(snapshot)?;
    let mut cutoffs = BTreeMap::new();
    let mut plan = PlanState::new(snapshot, &graph, &calendars)?;
    plan.cutoffs = Some(&mut cutoffs);
    net_pools(snapshot, &graph, &calendars, plan)?;
    Ok(cutoffs)
}

fn net_pools<'a>(
    snapshot: &'a PlanningSnapshot,
    graph: &SourcingGraph,
    calendars: &CalendarIndex<'_>,
    mut plan: PlanState<'a>,
) -> Result<(CompactPlanningResult<'a>, ProjectionInputs<'a>), PlanError> {
    let catalog = Catalog::new(snapshot);
    let by_id: BTreeMap<_, _> = snapshot.sources.iter().map(|s| (&s.id, s)).collect();
    let mut planned_orders = Pages::new();
    let mut peggings = Pages::new();
    let mut safety_floors = Vec::new();
    let mut receipts = Vec::new();
    let mut lot_messages = Vec::new();
    let subsidiaries: BTreeMap<_, _> = snapshot
        .sites
        .iter()
        .map(|site| (&site.site_location_id, &site.subsidiary_id))
        .collect();
    let mut visit = |node: &crate::NodeKey, plan: &mut PlanState<'a>| -> Result<(), PlanError> {
        let Some(mut pools) = plan.pending.remove(node) else {
            return Err(error::internal_invariant(format!(
                "each graph node must have exactly one turn in netting: {node:?}"
            )));
        };
        let key = (&node.item_id, &node.site_location_id);
        let Some(&policy) = catalog.policies.get(&key) else {
            if !pools.is_empty() {
                return Err(error::internal_invariant(format!(
                    "validated pool must have a policy for {node:?}"
                )));
            }
            return Ok(());
        };
        // Engineering holds block new orders but leave the common floor in force.
        let protect_floor = !policy.phantom
            && policy.planning_method != PlanningMethod::None
            && (policy.planning_method == PlanningMethod::Rop
                || policy.safety_stock_qty > Decimal::ZERO);
        if protect_floor {
            // Zero inventory can trigger a reorder or refill without any input rows.
            pools.entry(snapshot.common_pool_id.clone()).or_default();
        }
        if pools.is_empty() {
            return Ok(());
        }
        let sources = catalog
            .sources
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let routes =
            soft::replenishment(snapshot, node, policy, sources, calendars, &subsidiaries)?;
        for (pool_id, mut pool) in pools {
            let first_action = plan.result.actions.len();
            let mut requirements = plan.prepare_pool(&mut pool, policy, &pool_id)?;
            let pool_node = std::sync::Arc::new(PoolNodeKey {
                item_id: node.item_id.clone(),
                site_location_id: node.site_location_id.clone(),
                demand_pool_id: pool_id,
            });
            let common = (protect_floor && pool_node.demand_pool_id == snapshot.common_pool_id)
                .then(|| (*pool_node).clone());
            if let crate::Netting::MrpDates { combine_start } = snapshot.netting
                && !policy.phantom
            {
                if policy.planning_method == PlanningMethod::Rop
                    && let (Some(routes), Some(common_pool)) = (&routes, &common)
                {
                    routes.reorder(plan, &mut pool, requirements.clone(), common_pool)?;
                }
                dated::run(
                    plan,
                    &mut pool,
                    &pool_node,
                    policy,
                    routes.as_ref(),
                    common.is_some(),
                    (combine_start, snapshot.open_order_tolerance_days),
                )
                .map_err(|e| e.at_lot_limit(node, plan.rows.limit, plan.rows.remaining))?;
                if let Some(routes) = &routes {
                    places::record(plan, &pool, &pool_node, policy, false);
                    explode::run(plan, &pool, &catalog, &graph.nodes[node], routes)?;
                }
            } else if policy.requires_engineering_def {
                // Phantoms never consume stock. Other held items can wait for any
                // eligible receipt.
                if !policy.phantom {
                    soft::run(plan, &mut pool, requirements.clone(), None, None)?;
                }
            } else if policy.phantom {
                phantom::expand(plan, &pool, requirements.clone(), &catalog, |day| {
                    let (day, valid) = sources_for(sources, day, snapshot);
                    choose(valid.into_iter().map(|source| (source, ())), |_| None)
                        .map(|(source, ())| source)
                        .ok_or_else(|| error::missing_route(node.clone(), day, Box::new([])))
                })?;
            } else {
                if policy.planning_method == PlanningMethod::Rop
                    && let (Some(routes), Some(common_pool)) = (&routes, &common)
                {
                    routes
                        .reorder(plan, &mut pool, requirements.clone(), common_pool)
                        .map_err(|e| e.at_lot_limit(node, plan.rows.limit, plan.rows.remaining))?;
                }
                early::free_unused(plan, &mut pool, &pool_node, policy.safety_stock_qty)?;
                let floor = common
                    .as_ref()
                    .filter(|_| policy.safety_stock_qty > Decimal::ZERO);
                let safety_stock_qty = floor.map_or(Decimal::ZERO, |_| policy.safety_stock_qty);
                let mut kept = match &routes {
                    Some(routes) => moved::keep_orders(plan, &mut pool, routes, safety_stock_qty)?,
                    None => Vec::new(),
                };
                soft::run(
                    plan,
                    &mut pool,
                    requirements.clone(),
                    routes.as_ref(),
                    floor,
                )
                .map_err(|e| e.at_lot_limit(node, plan.rows.limit, plan.rows.remaining))?;
                // The lots of a period can restore the safety stock.
                let refills = floor.is_some() && policy.lot_sizing_rule == LotSizingRule::Poq;
                if plan.with_capacity
                    && let Some(routes) = &routes
                {
                    places::settle(routes, plan, &mut pool, refills)?;
                }
                moved::join_parts(&pool, &mut kept);
                early::join_parts(plan, &mut pool)?;
                moved::add_pegs(plan, &mut pool, routes.as_ref(), kept)?;
                if let Some(routes) = &routes {
                    moved::plan_releases(plan, &pool, routes, policy, safety_stock_qty)?;
                    places::record(plan, &pool, &pool_node, policy, refills);
                    explode::run(plan, &pool, &catalog, &graph.nodes[node], routes)?;
                }
            }
            if snapshot.netting.present() {
                early::settle(plan, &mut pool, &pool_node, first_action)?;
            }
            requirements.end = plan.result.requirements.len();
            // Netting is over, so the parts of real orders get their real need dates.
            for (id, real) in &pool.real_rows {
                let row = id.slot() - plan.completed.len();
                plan.result.requirements[row].need_date = real.need_date;
            }
            if snapshot.netting.present() {
                places::prefer_receipts(plan, &mut pool)?;
            }
            if policy.requires_engineering_def {
                hold::run(plan, &pool, requirements.clone());
            }
            if let Some(node) = common {
                safety_floors.push(SafetyFloor {
                    node,
                    policy: policy.safety_stock_policy,
                    safety_stock_qty: policy.safety_stock_qty,
                    protected_qty: protected_qty(policy, sources, snapshot)?,
                    requirements: plan.completed.len()..plan.completed.len() + requirements.end,
                    unassigned: pool
                        .queue
                        .iter()
                        .filter(|key| !matches!(key, SupplyRef::LotInventory { .. }))
                        .map(|key| (key.clone(), pool.supplies[key].remaining_qty))
                        .collect(),
                    distant: pool
                        .distant_floor_supply()
                        .map(|(key, balance)| (key.clone(), balance.remaining_qty))
                        .collect(),
                    expiring: pool
                        .supplies
                        .values()
                        .filter(|balance| !balance.remaining_qty.is_zero())
                        .filter_map(|balance| {
                            Some((balance.last_usable_date?, balance.remaining_qty))
                        })
                        .collect(),
                });
            }
            let orders = &plan.result.planned_orders;
            if plan.with_capacity && !orders.is_empty() {
                lot_messages.push(LotMessages {
                    action: plan.result.actions.len(),
                    receipt: receipts.len(),
                    orders: planned_orders.len()..planned_orders.len() + orders.len(),
                });
            }
            actions::run(
                &pool,
                policy,
                &plan.result.requirements[requirements],
                &plan.result.planned_orders,
                snapshot,
                &mut plan.result.actions,
                &mut receipts,
            );
            drop(pool);
            let mut keys = BTreeSet::new();
            for peg in std::mem::take(&mut plan.result.peggings) {
                peggings.push(Peg::new(peg, &mut keys));
            }
            for order in std::mem::take(&mut plan.result.planned_orders) {
                let source = by_id[&order.item_source_id];
                planned_orders.push(Order::new(
                    order,
                    planned_orders.len(),
                    pool_node.clone(),
                    source,
                ));
            }
            plan.places.clear();
            let rows = std::mem::take(&mut plan.result.requirements);
            for (row, key) in rows.into_iter().zip(plan.keys.drain(..)) {
                plan.completed.push(Row::new(row, pool_node.clone(), &key));
                plan.requirement_keys.push(key);
            }
        }
        Ok(())
    };
    for node in &graph.order {
        visit(node, &mut plan)?;
    }
    plan.resolve_parents(snapshot);
    Ok((
        CompactPlanningResult {
            requirements: plan.completed,
            planned_orders,
            peggings,
            actions: plan.result.actions,
            planned_order_loads: plan.result.planned_order_loads,
            capacity_loads: plan.result.capacity_loads,
            capacity_delays: Vec::new(),
            lot_origins: None,
        },
        ProjectionInputs {
            requirement_keys: plan.requirement_keys,
            safety_floors,
            kept_firm_orders: plan.kept_firm_orders,
            receipts,
            existing: plan.existing,
            lots: plan.lots,
            links: plan.links,
            lot_messages,
        },
    ))
}

// Until snapshot links are resolved at the end of the run, only phantom children
// have a parent ID. Planned order references are never valid snapshot demand keys.
fn is_snapshot_requirement(demand: &DemandRef, parent: Option<ReqId>) -> bool {
    parent.is_none()
        && !matches!(
            demand,
            DemandRef::PlannedWorkOrder(_) | DemandRef::PlannedTransferOrder(_)
        )
}

impl<'a> PlanState<'a> {
    fn new(
        snapshot: &'a PlanningSnapshot,
        graph: &SourcingGraph,
        calendars: &CalendarIndex<'_>,
    ) -> Result<Self, PlanError> {
        let (pending, retained_orders) = state::group(snapshot, graph, calendars)?;
        let remaining = snapshot
            .max_plan_rows
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(usize::MAX);
        Ok(Self {
            parents: dated::parents(snapshot)?,
            with_capacity: snapshot.capacity.is_some(),
            existing: match snapshot.capacity {
                Some(_) => Some(Bookings::preload(snapshot)?),
                None => None,
            },
            snapshot_date: snapshot.snapshot_date,
            calc_horizon_date: snapshot.calc_horizon_date,
            pending,
            #[cfg(feature = "test-util")]
            trace: None,
            #[cfg(feature = "test-util")]
            cutoffs: None,
            retained_orders,
            plan_releases: BTreeMap::new(),
            kept_firm_orders: BTreeSet::new(),
            places: Vec::new(),
            keys: Vec::new(),
            lots: Vec::new(),
            links: Vec::new(),
            requirement_keys: Pages::new(),
            completed: Pages::new(),
            result: PlanningResult {
                planned_order_loads: Vec::new(),
                capacity_loads: Vec::new(),
                requirements: Vec::new(),
                peggings: Vec::new(),
                planned_orders: Vec::new(),
                actions: Vec::new(),
            },
            rows: PlanRows {
                limit: snapshot.max_plan_rows,
                remaining,
                next_requirement: ReqId(1),
                next_order: PlannedOrderId(1),
            },
        })
    }

    fn prepare_demands(
        &self,
        pool: &mut state::PoolState<'_>,
        policy: &ItemPlanningPolicy,
    ) -> Result<(), PlanError> {
        let (today, horizon) = (self.snapshot_date, self.calc_horizon_date);
        // All parents have now contributed their demands to this pool.
        if let Some(parents) = &self.parents {
            dated::sort(pool, parents);
        } else {
            pool.sort_demands(self.with_capacity.then_some(&self.lots));
        }
        forecast::consume(&mut pool.demands, policy)?;
        let first_bucket = today
            .checked_sub_days(Days::new(policy.forecast_consume_back_days.into()))
            .unwrap_or(NaiveDate::MIN);
        let forecast_window = first_bucket..=horizon;
        pool.demands.retain(|pending| {
            // Buckets outside the window participate only in matching. Later
            // sales still need a requirement if the caller supplied a lock.
            let date = pending.need_date;
            let excluded = pending.snapshot().is_some_and(|d| match &d.demand {
                DemandRef::Forecast(_) => !forecast_window.contains(&date),
                sale @ (DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_)) => {
                    date > horizon && !pool.allocations.iter().any(|a| &a.demand == sale)
                }
                _ => false,
            });
            !excluded && !pending.quantity.is_zero()
        });
        Ok(())
    }

    fn prepare_pool(
        &mut self,
        pool: &mut state::PoolState<'a>,
        policy: &ItemPlanningPolicy,
        pool_id: &ExtKey,
    ) -> Result<Range<usize>, PlanError> {
        self.prepare_demands(pool, policy)?;
        self.result
            .requirements
            .reserve(pool.demands.len().min(self.rows.remaining));
        for pending in std::mem::take(&mut pool.demands) {
            // Components and dispatches already reserved their rows at explosion.
            let part = pending.details.as_ref().and_then(|d| d.part.as_ref());
            let real = part.map(|part| part.row);
            if self.rows.limit.is_some()
                && pending.snapshot().is_some()
                && real.is_none_or(|row| !row.early)
            {
                self.rows.reserve(1)?;
            }
            let id = self.rows.next_requirement;
            if policy.phantom {
                // Snapshot forecasts may have been consumed during preparation.
                let basis = pending
                    .details
                    .as_ref()
                    .and_then(|d| d.basis)
                    .unwrap_or_else(|| pending.quantity.into());
                pool.phantom_basis.insert(id, basis);
            }
            if let Some(row) = real {
                pool.real_rows.insert(id, row);
            }
            pool.open_qty.insert(id, pending.quantity);
            pool.requirement_priority.insert(id, pending.priority);
            self.add_requirement(
                pending,
                PoolNodeKey {
                    item_id: policy.item_id.clone(),
                    site_location_id: policy.site_location_id.clone(),
                    demand_pool_id: pool_id.clone(),
                },
            );
            let row = &self.result.requirements[id.slot() - self.completed.len()];
            if let Some(parents) = &self.parents
                && let Some(parent) = row.enables_supply.as_ref().and_then(|key| parents.get(key))
            {
                pool.real_rows.insert(
                    id,
                    state::RealRow {
                        need_date: parent.scheduled,
                        early: false,
                    },
                );
            }
            if row.need_date > self.calc_horizon_date
                && row
                    .enables_supply
                    .as_ref()
                    .is_some_and(|order| self.retained_orders.contains(order))
            {
                pool.future_inputs.insert(id);
            }
            if let Some(output) = state::output_of_user(row)
                && pool.supplies.contains_key(&output)
            {
                pool.rework.register(id, output);
            }
        }
        let requirements = 0..self.result.requirements.len();
        if !policy.phantom {
            hard::pre_match(
                pool,
                &self.result.requirements[requirements.clone()],
                &mut self.result.peggings,
                &mut self.result.actions,
            )?;
        }
        Ok(requirements)
    }

    fn add_requirement(&mut self, pending: state::PendingDemand<'a>, node: PoolNodeKey) {
        let (demand, bom_operation_line_id, enables_supply, parent_requirement_id) =
            if let Some(d) = pending.details {
                (d.demand, d.line, d.enables_supply, d.phantom_parent)
            } else {
                let (id, demand, line) = pending.key.planned_demand();
                (
                    demand,
                    line.cloned(),
                    Some(EnabledSupply::PlannedOrder(id)),
                    None,
                )
            };
        let id = self.rows.next_requirement;
        self.rows.next_requirement.0 += 1;
        assert!(
            id.slot() == self.completed.len() + self.result.requirements.len()
                && self.keys.len() == self.result.requirements.len(),
            "requirement {id:?} and its business key must be appended together in sequence"
        );
        self.keys.push(pending.key);
        self.result.requirements.push(Requirement {
            id,
            node,
            demand,
            bom_operation_line_id,
            enables_supply,
            parent_requirement_id,
            need_date: pending.need_date,
            required_qty: pending.quantity,
            // Only reconciliation sets coverage, even after netting assigns pegs.
            covered_on_time_qty: Decimal::ZERO,
            covered_late_qty: Decimal::ZERO,
            uncovered_qty: pending.quantity,
            projected_coverage_date: None,
            at_risk: false,
        });
    }

    // A snapshot parent can sort after its child or be outside the run's scope.
    fn resolve_parents(&mut self, snapshot: &PlanningSnapshot) {
        let parents: BTreeMap<_, _> = snapshot
            .demands
            .iter()
            .filter_map(|d| Some((&d.demand, d.parent.as_ref()?)))
            .collect();
        if parents.is_empty() {
            return;
        }
        let ids: BTreeMap<_, _> = self
            .completed
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                let d = row.details()?;
                is_snapshot_requirement(&d.demand, d.parent).then(|| (d.demand.clone(), i))
            })
            .collect();
        for (child, parent) in parents {
            if let (Some(child), Some(&parent)) = (ids.get(child), ids.get(parent)) {
                self.completed[*child].set_parent(ReqId::from_slot(parent));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use super::{run, state};
    use crate::{
        ActionType, DemandRef, ExtKey, NodeKey, OpeningStock, PlanError, PlannedOrderId,
        PlanningResult, PlanningSnapshot, PoolNodeKey, ReqId, SafetyStockPolicy, TriggerType,
        fixture::{SnapshotBuilder, day},
        graph, qty,
        schedule::CalendarIndex,
        validate,
    };

    pub(super) fn net(snapshot: &PlanningSnapshot) -> Result<PlanningResult, PlanError> {
        validate(snapshot)?;
        run(
            snapshot,
            &graph::build(snapshot)?,
            &CalendarIndex::new(snapshot)?,
        )
        .map(|(result, _)| result.into_owned())
    }

    fn grouped(snapshot: &PlanningSnapshot) -> Result<state::PendingNodes<'_>, PlanError> {
        validate(snapshot)?;
        state::group(
            snapshot,
            &graph::build(snapshot)?,
            &CalendarIndex::new(snapshot)?,
        )
        .map(|(pending, _)| pending)
    }

    fn pool<'a, 's>(
        nodes: &'a state::PendingNodes<'s>,
        key: &PoolNodeKey,
    ) -> &'a state::PoolState<'s> {
        let node = NodeKey {
            item_id: key.item_id.clone(),
            site_location_id: key.site_location_id.clone(),
        };
        &nodes[&node][&key.demand_pool_id]
    }

    #[test]
    fn u1_unrelated_job_still_needs_one_motor_refill() -> Result<(), PlanError> {
        check_motor_floor(2)
    }

    #[test]
    fn u1_ordinary_sale_keeps_its_motor_refill_on_the_cutoff_date() -> Result<(), PlanError> {
        check_motor_floor(1)
    }

    fn check_motor_floor(ordinary_day: i32) -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let motor = b.item("motor");
        b.buy(&pump, 0);
        b.buy(&motor, 0);
        let stock = b.free_stock(&motor, 2);
        let po = b.po(&motor, 2, 2);
        let sale = b.sale(&pump, 1, 1);
        let job = b.work_order(&pump, 1, 2, 3, Some(1));
        b.hard_allocation(&job, &sale, 1);
        let retained = b.work_order_input(&job, &motor, 1, 2);
        let ordinary = if ordinary_day == 1 {
            b.sale(&motor, 1, 1)
        } else {
            let later = b.sale(&pump, 1, 4);
            let other = b.work_order(&pump, 1, 2, 3, Some(1));
            b.hard_allocation(&other, &later, 1);
            b.work_order_input(&other, &motor, 1, 2)
        };
        let mut s = b.build();
        s.display_horizon_date = day(1);
        s.calc_horizon_date = day(1);
        s.policies[1].safety_stock_qty = Decimal::TWO;
        s.policies[1].safety_stock_policy = SafetyStockPolicy::Hard;

        let result = crate::plan(&s)?;
        for (demand, supply) in [(retained, po), (ordinary, stock)] {
            let row = result.requirement(&demand).expect("motor requirement");
            assert_eq!(row.covered_on_time_qty, Decimal::ONE);
            assert_eq!(
                result.pegs(row.id).next().expect("motor peg").supply,
                supply
            );
        }
        let refills: Vec<_> = result
            .planned_orders_for_node(&motor)
            .map(|lot| (lot.trigger_type, lot.available_date, lot.quantity))
            .collect();
        assert_eq!(
            refills,
            [(
                TriggerType::SafetyStockRefill,
                day(ordinary_day),
                Decimal::ONE
            )]
        );
        assert_eq!(result.actions_by_type(ActionType::Shortage).count(), 0);
        Ok(())
    }

    #[test]
    fn shuffled_rows_preserve_pool_balances_and_graph_order_ids() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let parent = b.item("z-assembly");
        let child = b.item("a-part");
        let bom = b.bom(&parent);
        b.component(&bom, &child, 1);
        b.make(&parent, &bom, 1);
        b.buy(&child, 1);
        let project = PoolNodeKey {
            demand_pool_id: ExtKey("project".into()),
            ..parent.clone()
        };
        let part = b.sale(&child, 1, 0);
        let isolated = b.sale(&project, 1, 1);
        let assembly = b.sale(&parent, 8, 2);
        let earlier = b.sale(&parent, 1, 1);
        let free = b.free_stock(&parent, 2);
        let hard = b.hard_inventory(&parent, 2);
        let blocked = b.blocked_inventory(&parent, 3);
        let other = b.blocked_inventory(&project, 1);
        let line = b.hard_allocation(&hard, &assembly, 2);
        b.hard_allocation_portion(&line, &blocked, &assembly, 3);
        b.hard_allocation(&other, &isolated, 1);
        b.po(&parent, 2, 3);
        b.po(&parent, 1, 1);
        b.po(&project, 4, 2);
        let mut snapshot = b.build();
        snapshot.opening_stock.push(OpeningStock {
            node: parent.clone(),
            free_qty: Decimal::ONE,
            expiring: Default::default(),
            hard_inventory: Default::default(),
        });
        let mut shuffled = snapshot.clone();
        shuffled.policies.reverse();
        shuffled.sources.reverse();
        shuffled.demands.reverse();
        shuffled.supplies.reverse();
        shuffled.opening_stock.reverse();
        shuffled.blocked_inventory.reverse();
        shuffled.hard_allocations.reverse();

        let nodes = grouped(&snapshot)?;
        assert_eq!(nodes, grouped(&shuffled)?);
        let common = pool(&nodes, &parent);
        assert_eq!(common.allocations.len(), 2);
        assert_eq!(pool(&nodes, &project).allocations.len(), 1);
        assert_eq!(common.supplies[&free].remaining_qty, Decimal::from(3));
        assert_eq!(common.supplies[&hard].remaining_qty, Decimal::from(2));
        assert!(!common.supplies[&hard].uncertain);
        assert!(common.supplies[&blocked].uncertain);
        assert_eq!(common.supplies[&blocked].remaining_qty, Decimal::from(3));
        assert!(!common.supplies.contains_key(&other));
        assert!(!common.queue.contains(&hard));
        assert!(!common.queue.contains(&blocked));

        let result = crate::plan(&snapshot)?;
        assert_eq!(result, crate::plan(&shuffled)?);
        let ids: Vec<_> = result
            .requirements
            .iter()
            .map(|r| (r.id, &r.demand))
            .collect();
        assert_eq!(
            ids,
            [
                (ReqId(1), &earlier),
                (ReqId(2), &assembly),
                (ReqId(3), &isolated),
                (ReqId(4), &part)
            ]
        );
        let assignments: Vec<_> = result
            .peggings
            .iter()
            .filter(|p| p.pegging_type == crate::PeggingType::Hard)
            .map(|p| (p.requirement_id, &p.supply))
            .collect();
        assert_eq!(
            assignments,
            [(ReqId(2), &hard), (ReqId(2), &blocked), (ReqId(3), &other)]
        );
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].node, child);
        assert_eq!(
            result
                .actions
                .iter()
                .map(|a| a.action_type)
                .collect::<Vec<_>>(),
            [
                ActionType::BlockedAllocation,
                ActionType::Cancel,
                ActionType::BlockedAllocation,
                ActionType::Cancel,
                ActionType::PastDueRelease,
                ActionType::RescheduleOut,
            ]
        );
        Ok(())
    }

    #[test]
    fn phantom_requirement_skips_hard_matching() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("phantom");
        let bom = b.bom(&item);
        b.make(&item, &bom, 0);
        let stock = b.blocked_inventory(&item, 1);
        let sale = b.sale(&item, 1, 2);
        b.hard_allocation(&stock, &sale, 1);
        let mut snapshot = b.build();
        snapshot.policies[0].phantom = true;

        let result = net(&snapshot)?;
        assert_eq!(result.requirements[0].demand, sale);
        assert!(result.peggings.is_empty());
        assert!(result.actions.is_empty());
        Ok(())
    }

    #[test]
    fn free_stock_sums_exactly_in_both_row_orders() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        // The fractions sum to one, but neither fits beside MAX - 1 on its own.
        let free = b.free_stock(&item, qty::checked_sub(Decimal::MAX, Decimal::ONE)?);
        let mut snapshot = b.build();
        for free_qty in [Decimal::new(6, 1), Decimal::new(4, 1)] {
            snapshot.opening_stock.push(OpeningStock {
                node: item.clone(),
                free_qty,
                expiring: Default::default(),
                hard_inventory: Default::default(),
            });
        }
        let mut reversed = snapshot.clone();
        reversed.opening_stock.reverse();
        for rows in [&reversed, &snapshot] {
            let nodes = grouped(rows)?;
            assert_eq!(
                pool(&nodes, &item).supplies[&free].remaining_qty,
                Decimal::MAX
            );
        }
        Ok(())
    }

    #[test]
    fn queue_orders_free_stock_then_date_type_and_key() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let last = b.po(&item, 2, 1);
        let job = b.work_order(&item, 2, 0, 2, Some(2));
        let first = b.po(&item, 2, 2);
        let second = b.po(&item, 2, 2);
        let today = b.po_release(&item, 2, 0);
        let stock = b.free_stock(&item, 1);
        let mut snapshot = b.build();
        snapshot.supplies[0].available_date = Some(day(3));
        snapshot.supplies.reverse();
        let nodes = grouped(&snapshot)?;
        assert_eq!(
            pool(&nodes, &item).queue,
            [stock, today, first, second, job, last]
        );
        Ok(())
    }

    #[test]
    fn an_overdue_po_counts_for_the_reorder_position_and_an_undated_one_does_not()
    -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("gear");
        b.buy(&item, 1);
        let po = b.po(&item, 10, -3);
        let mut snapshot = b.build();
        let policy = &mut snapshot.policies[0];
        policy.planning_method = crate::PlanningMethod::Rop;
        policy.reorder_point_qty = Some(5.into());
        policy.lot_sizing_rule = crate::LotSizingRule::MinMax;
        policy.max_stock_qty = Some(12.into());

        for eta in [None, Some(-1), Some(0), Some(1)] {
            snapshot.supplies[0].revised_eta_date = eta.map(day);
            assert!(!pool(&grouped(&snapshot)?, &item).supplies[&po].uncertain);
            assert!(crate::plan(&snapshot)?.planned_orders.is_empty());
        }

        snapshot.supplies[0].revised_eta_date = None;
        snapshot.supplies[0].fixed_receipt_date = None;
        snapshot.supplies[0].available_date = None;
        let result = crate::plan(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(12));
        assert!(pool(&grouped(&snapshot)?, &item).supplies[&po].uncertain);
        Ok(())
    }

    #[test]
    fn overdue_pos_join_the_queue_today_and_undated_ones_stay_out() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let weekdays = b.calendar(0b001_1111);
        let site = b.site(&weekdays);
        let item = b.item_at("part", &site);
        b.buy(&item, 1);
        let overdue = b.po(&item, 2, -1);
        let revised = b.po(&item, 3, -2);
        let undated = b.po(&item, 4, 1);
        let mut snapshot = b.build();
        snapshot.supplies[0].available_date = Some(day(1));
        snapshot.supplies[1].revised_eta_date = Some(day(4)); // Friday
        snapshot.supplies[1].gr_processing_days = 1;
        snapshot.supplies[2].available_date = None;

        let nodes = grouped(&snapshot)?;
        let pool = pool(&nodes, &item);
        assert_eq!(pool.supplies[&overdue].netting_date, Some(day(0)));
        assert!(!pool.supplies[&overdue].uncertain);
        assert!(pool.supplies[&undated].uncertain);
        assert_eq!(pool.uncertain, [undated]);
        assert_eq!(pool.supplies[&revised].netting_date, Some(day(7))); // Monday
        assert!(!pool.supplies[&revised].uncertain);
        assert_eq!(pool.queue, [overdue, revised]);
        Ok(())
    }

    #[test]
    fn only_receipts_past_the_inclusive_horizon_are_kept_for_review() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let at_end = b.po(&item, 2, 180);
        let later = b.po(&item, 3, 181);
        let snapshot = b.build();
        let nodes = grouped(&snapshot)?;
        let pool = pool(&nodes, &item);
        assert_eq!(pool.queue, [at_end]);
        assert_eq!(pool.beyond_horizon, [later]);
        assert!(pool.uncertain.is_empty());
        Ok(())
    }

    #[test]
    fn demands_sort_by_need_priority_and_key_with_unsettled_coverage() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let first_key = b.sale(&item, 1, 2);
        let second_key = b.sale(&item, 2, 2);
        let urgent = b.sale(&item, 3, 2);
        let job = b.work_order(&item, 1, 0, 3, Some(3));
        let earliest = b.work_order_input(&job, &item, 4, 1);
        let mut snapshot = b.build();
        snapshot.demands[2].priority = -1;
        let input = &mut snapshot.demands[3];
        input.priority = 1;
        input.parent = Some(second_key.clone());
        input.bom_operation_line_id = Some(ExtKey("line".into()));
        snapshot.demands.reverse();

        let result = net(&snapshot)?;
        let demands: Vec<_> = result.requirements.iter().map(|r| &r.demand).collect();
        assert_eq!(demands, [&earliest, &urgent, &first_key, &second_key]);
        let row = &result.requirements[0];
        assert_eq!(row.parent_requirement_id, Some(ReqId(4)));
        assert_eq!(
            row.bom_operation_line_id,
            snapshot.demands[0].bom_operation_line_id
        );
        assert_eq!(row.enables_supply, snapshot.demands[0].enables_supply);
        assert_eq!(row.required_qty, Decimal::from(4));
        assert_eq!(row.need_date, day(1));
        for row in result.requirements {
            assert_eq!(row.uncovered_qty, row.required_qty);
            assert_eq!(row.covered_on_time_qty, Decimal::ZERO);
            assert_eq!(row.covered_late_qty, Decimal::ZERO);
            assert_eq!(row.projected_coverage_date, None);
            assert!(!row.at_risk);
        }
        Ok(())
    }

    #[test]
    fn work_order_input_key_precedes_bom_line_on_the_same_day() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let job = b.work_order(&item, 1, 0, 3, Some(3));
        b.work_order_input(&job, &item, 1, 2);
        b.work_order_input(&job, &item, 1, 2);
        let mut snapshot = b.build();
        let first = DemandRef::WorkOrderOperationLine(ExtKey("input-1".into()));
        let second = DemandRef::WorkOrderOperationLine(ExtKey("input-2".into()));
        snapshot.demands[0].demand = second.clone();
        snapshot.demands[0].bom_operation_line_id = Some(ExtKey("line-a".into()));
        snapshot.demands[1].demand = first.clone();
        snapshot.demands[1].bom_operation_line_id = Some(ExtKey("line-b".into()));

        let result = net(&snapshot)?;
        assert_eq!(result.requirements[0].demand, first);
        assert_eq!(result.requirements[1].demand, second);
        Ok(())
    }

    #[test]
    fn bom_line_breaks_ties_for_the_same_planned_demand() {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.sale(&item, 1, 2);
        b.sale(&item, 2, 2);
        let mut pool = state::PoolState::default();
        for (mut demand, line) in b.build().demands.into_iter().zip(["b", "a"]) {
            demand.demand = DemandRef::PlannedWorkOrder(PlannedOrderId(1));
            demand.bom_operation_line_id = Some(ExtKey(line.into()));
            pool.demands.push(demand.into());
        }
        pool.sort_demands(None);
        assert_eq!(pool.demands[0].quantity, Decimal::from(2));
    }

    #[test]
    fn phantom_parent_breaks_ties_for_the_same_demand_and_line() {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.sale(&item, 1, 2);
        let mut leaf = b.build().demands.remove(0);
        leaf.bom_operation_line_id = Some(ExtKey("line".into()));
        let mut pool = state::PoolState::default();
        for id in [ReqId(2), ReqId(1)] {
            let mut pending = state::PendingDemand::from(leaf.clone());
            pending.details.as_mut().unwrap().phantom_parent = Some(id);
            pool.demands.push(pending);
        }
        pool.sort_demands(None);
        assert_eq!(
            pool.demands[0].details.as_ref().unwrap().phantom_parent,
            Some(ReqId(1))
        );
    }
}
