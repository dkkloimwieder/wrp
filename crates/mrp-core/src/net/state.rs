//! Pool balances and stable input order for the stages of netting.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::{
    DemandOccurrence, DemandRef, EnabledSupply, ExtKey, HardAllocation, NodeKey, OrderType,
    PlanError, PlanningSnapshot, PoolNodeKey, ProposalId, ReqId, Requirement, SupplyKind,
    SupplyOccurrence, SupplyRef,
    graph::SourcingGraph,
    qty,
    schedule::{CalendarIndex, add_gr_days},
};

/// Each graph node owns its pools in ascending demand pool ID order.
pub(super) type PendingNodes<'a> = BTreeMap<NodeKey, BTreeMap<ExtKey, PoolState<'a>>>;

/// Break equal date and priority ties before comparing business keys.
/// Descendants of a refill inherit its rank through every level of explosion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DemandRank {
    Regular,
    SafetyStockRefill,
}

/// Numeric priority and tie rank travel together through planned lots.
pub(super) type Priority = (i32, DemandRank);

/// A phantom child retains its parent's demand key, so its lineage needs a run-local ID.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PendingDemand {
    pub(super) occurrence: DemandOccurrence,
    pub(super) rank: DemandRank,
    pub(super) phantom_parent: Option<ReqId>,
    /// Preserve the full BOM path even when the occurrence is rounded for display.
    pub(super) basis: qty::RequirementBasis,
}

impl From<DemandOccurrence> for PendingDemand {
    fn from(occurrence: DemandOccurrence) -> Self {
        Self {
            basis: occurrence.quantity.into(),
            occurrence,
            rank: DemandRank::Regular,
            phantom_parent: None,
        }
    }
}

/// One balance per supply, shared by hard matching and the soft supply queue.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PoolState<'a> {
    pub(super) demands: Vec<PendingDemand>,
    /// Unassigned quantities in requirement order, independent of dated coverage.
    pub(super) open_qty: BTreeMap<ReqId, Decimal>,
    /// Only phantom rows continue expansion without a new lot quantity.
    pub(super) phantom_basis: BTreeMap<ReqId, qty::RequirementBasis>,
    /// Priority includes the rank inherited from the parent lot.
    pub(super) requirement_priority: BTreeMap<ReqId, Priority>,
    /// A refill can gain regular priority during assignment, before explosion.
    pub(super) proposal_priority: BTreeMap<ProposalId, Priority>,
    pub(super) allocations: Vec<&'a HardAllocation>,
    /// Includes individually reserved stock, which never enters the queue.
    pub(super) supplies: BTreeMap<SupplyRef, SupplyBalance<'a>>,
    /// Immediately usable free stock followed by eligible dated receipts.
    pub(super) queue: VecDeque<SupplyRef>,
    /// External receipts without reliable dates, still available to hard matches.
    pub(super) uncertain: Vec<SupplyRef>,
    /// Needs beyond the cutoff on a retained dependency chain.
    pub(super) future_inputs: BTreeSet<ReqId>,
    /// Independent receipts through the last retained need. Excluded from ROP.
    pub(super) beyond_horizon: VecDeque<SupplyRef>,
    /// Free stock consumed by retained needs, excluding direct matches to later receipts.
    pub(super) retained_depletion: Decimal,
}

/// Nominal timing and unassigned quantity before dependency propagation.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SupplyBalance<'a> {
    /// Existing receipts borrow their key. Surplus inherits the triggering need and split.
    pub(super) durable_key: Cow<'a, str>,
    /// Original receipt for action targeting and the fixed date of uncertain supply.
    pub(super) receipt: Option<&'a SupplyOccurrence>,
    pub(super) remaining_qty: Decimal,
    /// On-hand inventory has no date. An overdue receipt can retain a stale date.
    pub(super) netting_date: Option<NaiveDate>,
    /// True for blocked inventory and receipts whose date cannot be used.
    pub(super) uncertain: bool,
}

fn demand_key(
    pending: &PendingDemand,
) -> (
    NaiveDate,
    Priority,
    &str,
    &DemandRef,
    &Option<ExtKey>,
    Option<ReqId>,
) {
    let demand = &pending.occurrence;
    (
        demand.need_date,
        (demand.priority, pending.rank),
        &demand.durable_key,
        &demand.demand,
        &demand.bom_operation_line_id,
        pending.phantom_parent,
    )
}

impl SupplyBalance<'_> {
    // Free stock has no date. Existing receipts win same-day ties with new lots.
    fn queue_key<'a>(
        &'a self,
        key: &'a SupplyRef,
    ) -> (Option<NaiveDate>, bool, &'a str, &'a SupplyRef) {
        (
            self.netting_date,
            matches!(key, SupplyRef::Planned(_)),
            &self.durable_key,
            key,
        )
    }
}

impl<'a> PoolState<'a> {
    pub(super) fn sort_demands(&mut self) {
        self.demands
            .sort_unstable_by(|a, b| demand_key(a).cmp(&demand_key(b)));
    }

    fn index_supplies(&mut self, horizon: NaiveDate) {
        let mut eligible = Vec::new();
        for (key, balance) in &self.supplies {
            if matches!(key, SupplyRef::HardInventory { .. }) {
                continue;
            }
            if balance.uncertain {
                self.uncertain.push(key.clone());
            } else if balance.remaining_qty > Decimal::ZERO {
                eligible.push(balance.queue_key(key));
            }
        }
        eligible.sort_unstable();
        for (date, _, _, key) in eligible {
            if date <= Some(horizon) {
                self.queue.push_back(key.clone());
            } else if self.supplies[key].receipt.is_some_and(|r| match r.kind {
                // Future production and dispatch inputs can be absent from the snapshot.
                SupplyKind::PurchaseOrderLine
                | SupplyKind::PurchaseOrderLineRelease
                | SupplyKind::TransferInTransit => true,
                SupplyKind::Commitment => r.commitment_order_type == Some(OrderType::Purchase),
                _ => false,
            }) {
                self.beyond_horizon.push_back(key.clone());
            }
        }
    }

    // Existing receipts precede proposal surplus on the same day.
    pub(super) fn future_receipt_first(&self, need: &Requirement) -> bool {
        self.beyond_horizon.front().is_some_and(|next| {
            self.supplies[next].netting_date <= Some(need.need_date)
                && self.future_inputs.contains(&need.id)
                && self.queue.front().is_none_or(|head| {
                    self.supplies[next].queue_key(next) < self.supplies[head].queue_key(head)
                })
        })
    }

    /// Share a single credit limit across receipts in availability order.
    pub(super) fn future_floor_receipts(
        &self,
    ) -> impl Iterator<Item = Result<(&SupplyRef, Decimal), PlanError>> {
        self.beyond_horizon
            .iter()
            .scan(self.retained_depletion, |left, key| {
                if left.is_zero() {
                    return None;
                }
                let amount = self.supplies[key].remaining_qty.min(*left);
                Some(qty::checked_sub(*left, amount).map(|rest| {
                    *left = rest;
                    (key, amount)
                }))
            })
    }

    /// Retain the lot balance and make any surplus available in chronological order.
    pub(super) fn add_lot(&mut self, key: SupplyRef, balance: SupplyBalance<'a>) {
        // The calculation horizon limits existing receipts only.
        if balance.remaining_qty > Decimal::ZERO {
            let position = balance.queue_key(&key);
            let index = self
                .queue
                .partition_point(|other| self.supplies[other].queue_key(other) < position);
            self.queue.insert(index, key.clone());
        }
        let previous = self.supplies.insert(key, balance);
        assert!(
            previous.is_none(),
            "each proposal must have a unique supply key"
        );
    }
}

/// Returns the netting date and whether it is unreliable, even if a stale date remains.
pub(crate) fn receipt_timing(
    receipt: &SupplyOccurrence,
    as_of: NaiveDate,
    calendars: &CalendarIndex<'_>,
) -> Result<(Option<NaiveDate>, bool), PlanError> {
    let netting_date = match receipt.revised_eta {
        Some(eta) => {
            let site = calendars.site(&receipt.node.site_location_id)?;
            Some(add_gr_days(&site, eta, receipt.gr_processing_days)?)
        }
        None => receipt.available_date,
    };
    let physical = receipt.revised_eta.or(receipt.fixed_receipt_date);
    let uncertain = netting_date.is_none() || physical.is_some_and(|date| date < as_of);
    Ok((netting_date, uncertain))
}

fn receipt_balance<'a>(
    receipt: &'a SupplyOccurrence,
    as_of: NaiveDate,
    calendars: &CalendarIndex<'_>,
) -> Result<SupplyBalance<'a>, PlanError> {
    let (netting_date, uncertain) = receipt_timing(receipt, as_of, calendars)?;
    Ok(SupplyBalance {
        durable_key: Cow::Borrowed(&receipt.durable_key),
        receipt: Some(receipt),
        remaining_qty: receipt.remaining_qty,
        netting_date,
        uncertain,
    })
}

/// Returns the pool only when its site is in the graph's subsidiary scope.
fn pool_mut<'a, 's>(
    pending: &'a mut PendingNodes<'s>,
    key: &PoolNodeKey,
) -> Option<&'a mut PoolState<'s>> {
    let pools = pending.get_mut(&NodeKey {
        item_id: key.item_id.clone(),
        site_location_id: key.site_location_id.clone(),
    })?;
    Some(pools.entry(key.demand_pool_id.clone()).or_default())
}

/// Groups validated inputs by item, site and pool before graph traversal.
pub(super) fn group<'a>(
    snapshot: &'a PlanningSnapshot,
    graph: &SourcingGraph,
    calendars: &CalendarIndex<'_>,
) -> Result<(PendingNodes<'a>, BTreeSet<EnabledSupply>), PlanError> {
    let mut pending = graph
        .order
        .iter()
        .cloned()
        .map(|node| (node, BTreeMap::new()))
        .collect();
    // Combine small fractions before a large balance can exhaust decimal precision.
    let mut opening: Vec<_> = snapshot.opening_stock.iter().collect();
    opening.sort_unstable_by_key(|stock| (&stock.node, stock.free_qty));
    for stock in opening {
        let Some(pool) = pool_mut(&mut pending, &stock.node) else {
            continue;
        };
        if stock.free_qty > Decimal::ZERO {
            let key = SupplyRef::AggregatedInventory(stock.node.clone());
            let free = pool.supplies.entry(key).or_default();
            free.remaining_qty = qty::checked_add(free.remaining_qty, stock.free_qty)?;
        }
        for (id, &remaining_qty) in &stock.hard_inventory {
            pool.supplies.insert(
                SupplyRef::HardInventory {
                    inventory_id: id.clone(),
                },
                SupplyBalance {
                    remaining_qty,
                    ..Default::default()
                },
            );
        }
    }
    for blocked in &snapshot.blocked_inventory {
        if let Some(pool) = pool_mut(&mut pending, &blocked.node) {
            pool.supplies.insert(
                SupplyRef::HardInventory {
                    inventory_id: blocked.inventory_id.clone(),
                },
                SupplyBalance {
                    durable_key: Cow::default(),
                    receipt: None,
                    remaining_qty: blocked.quantity,
                    netting_date: None,
                    uncertain: true,
                },
            );
        }
    }
    // Evaluate ETA arithmetic in key order so calendar errors are stable too.
    let mut receipts: Vec<_> = snapshot.supplies.iter().collect();
    receipts.sort_unstable_by_key(|r| (&r.durable_key, r.kind, &r.id));
    for receipt in receipts {
        if let Some(pool) = pool_mut(&mut pending, &receipt.node) {
            let key = SupplyRef::External {
                kind: receipt.kind,
                id: receipt.id.clone(),
            };
            pool.supplies.insert(
                key,
                receipt_balance(receipt, snapshot.as_of_date, calendars)?,
            );
        }
    }

    let demands: BTreeMap<_, _> = snapshot.demands.iter().map(|d| (&d.demand, d)).collect();
    let mut roots = Vec::new();
    let mut upstream = BTreeMap::<_, Vec<_>>::new();
    for allocation in &snapshot.hard_allocations {
        // Validation guarantees both endpoints belong to the same pool.
        let demand = demands[&allocation.demand];
        if let Some(pool) = pool_mut(&mut pending, &demand.node) {
            pool.allocations.push(allocation);
            let SupplyRef::External { kind, id } = &allocation.supply else {
                continue;
            };
            let supplier = match kind {
                SupplyKind::WorkOrder => EnabledSupply::WorkOrder(id.clone()),
                SupplyKind::TransferAwaitingDispatch => {
                    EnabledSupply::TransferAwaitingDispatch(id.clone())
                }
                _ => continue,
            };
            if demand.need_date <= snapshot.calc_horizon_date {
                roots.push(supplier);
            } else if let Some(parent) = &demand.enables_supply {
                upstream.entry(parent).or_default().push(supplier);
            }
        }
    }
    for demand in demands.values() {
        if matches!(demand.demand, DemandRef::Forecast(_))
            && demand.node.demand_pool_id != snapshot.common_pool_id
        {
            continue;
        }
        if let Some(pool) = pool_mut(&mut pending, &demand.node) {
            pool.demands.push((*demand).clone().into());
        }
    }
    for pool in pending.values_mut().flat_map(|pools| pools.values_mut()) {
        // A split hard claim can connect several receipts to one job. Its peg
        // order also determines which dependency propagation visits first.
        pool.allocations.sort_unstable_by_key(|a| {
            (
                &demands[&a.demand].durable_key,
                &pool.supplies[&a.supply].durable_key,
                &a.allocation_line_id,
                &a.supply,
                &a.demand,
                a.open_qty,
            )
        });
        pool.index_supplies(snapshot.calc_horizon_date);
    }
    // A future allocation continues a chain but cannot start one. Visit
    // each order once, even for shared inputs and dependency cycles.
    let mut retained = BTreeSet::new();
    while let Some(order) = roots.pop() {
        if let Some(suppliers) = upstream.remove(&order) {
            roots.extend(suppliers);
        }
        retained.insert(order);
    }
    Ok((pending, retained))
}
