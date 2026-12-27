//! Ordered output for persistence and streaming serialization.

mod orders;
mod pegs;

pub(crate) use orders::Order;
pub use orders::PlannedOrderView;
pub use pegs::PeggingView;
pub(crate) use pegs::{Peg, Supply};

use std::{borrow::Cow, collections::BTreeMap, num::NonZeroU64, sync::Arc};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Serialize, Serializer};

use crate::{
    ActionMessage, CapacityLoad, DemandRef, EnabledSupply, ExtKey, LotGroupId, LotOrigin,
    PlannedOrderId, PlannedOrderLoad, PlanningResult, PoolNodeKey, ReqId, Requirement,
    net::Lineage, pages::Pages,
};

/// A lot that is late because other work has the hours of a work center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapacityDelay {
    /// The delayed lot.
    pub planned_order_id: PlannedOrderId,
    /// Calendar days after the date of the lot without other work.
    pub days: u32,
    /// First work center of the route without enough free hours.
    pub work_center_id: ExtKey,
}

/// Ordered plan borrowing source and component keys from its snapshot.
///
/// Serializes in the same order as [PlanningResult].
#[derive(Debug, Serialize)]
pub struct CompactPlanningResult<'a> {
    #[serde(serialize_with = "serialize_orders")]
    pub(crate) planned_orders: Pages<Order<'a>>,
    #[serde(serialize_with = "serialize_requirements")]
    pub(crate) requirements: Pages<Row<'a>>,
    #[serde(serialize_with = "serialize_pegs")]
    pub(crate) peggings: Pages<Peg>,
    pub(crate) actions: Vec<ActionMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) planned_order_loads: Vec<PlannedOrderLoad>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) capacity_loads: Vec<CapacityLoad>,
    // Not in the stored result. The messages have the same lots and dates.
    #[serde(skip)]
    pub(crate) capacity_delays: Vec<CapacityDelay>,
    #[cfg(feature = "test-util")]
    #[serde(skip)]
    pub(crate) cutoffs: Option<BTreeMap<ReqId, NaiveDate>>,
    // One row for each lot, only for a snapshot with a history.
    #[serde(skip)]
    pub(crate) lot_origins: Option<Vec<(LotOrigin, LotGroupId)>>,
}

fn serialize_orders<S: Serializer>(
    rows: &Pages<Order<'_>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(rows.iter().enumerate().map(|(i, row)| row.view(i)))
}

fn serialize_pegs<S: Serializer>(rows: &Pages<Peg>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(rows.iter().map(Peg::view))
}

fn serialize_requirements<S: Serializer>(
    rows: &Pages<Row<'_>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(rows.iter().enumerate().map(|(i, row)| row.view(i)))
}

impl CompactPlanningResult<'_> {
    /// Planned lots in ID order.
    pub fn planned_orders(&self) -> impl ExactSizeIterator<Item = PlannedOrderView<'_>> {
        self.planned_orders
            .iter()
            .enumerate()
            .map(|(i, row)| row.view(i))
    }

    /// Returns the planned order at a zero-based position.
    ///
    /// # Panics
    /// Panics if the position is outside the order ledger.
    pub fn planned_order_at(&self, position: usize) -> PlannedOrderView<'_> {
        self.planned_orders[position].view(position)
    }

    /// Original and derived needs in ID order.
    pub fn requirements(&self) -> impl ExactSizeIterator<Item = RequirementView<'_>> {
        self.requirements
            .iter()
            .enumerate()
            .map(|(i, row)| row.view(i))
    }
    /// Returns the requirement at a zero-based position.
    ///
    /// # Panics
    /// Panics if the position is outside the requirement ledger.
    pub fn requirement_at(&self, position: usize) -> RequirementView<'_> {
        self.requirements[position].view(position)
    }
    /// Assignments in matching order.
    pub fn peggings(&self) -> impl ExactSizeIterator<Item = PeggingView<'_>> {
        self.peggings.iter().map(Peg::view)
    }
    /// Returns the assignment at a zero-based position.
    ///
    /// # Panics
    /// Panics if the position is outside the peg ledger.
    pub fn pegging_at(&self, position: usize) -> PeggingView<'_> {
        self.peggings[position].view()
    }
    /// Messages in planner order.
    pub fn actions(&self) -> &[ActionMessage] {
        &self.actions
    }
    /// Lots with a message about missing hours, in ID order.
    pub fn capacity_delays(&self) -> &[CapacityDelay] {
        &self.capacity_delays
    }
    /// Seconds booked by planned order, operation and day.
    pub fn planned_order_loads(&self) -> &[PlannedOrderLoad] {
        &self.planned_order_loads
    }
    /// Work center loads by day.
    pub fn capacity_loads(&self) -> &[CapacityLoad] {
        &self.capacity_loads
    }

    /// Returns the values of a planned lot that a later plan needs.
    ///
    /// `None` only if the snapshot has no history, because a plan of the database
    /// does not need the memory. With a history, also an empty one, each lot has values.
    /// [PlanningResult] does not contain them.
    ///
    /// # Panics
    /// Panics if the snapshot has a history and the run has no such lot.
    pub fn lot_origin(&self, id: PlannedOrderId) -> Option<&LotOrigin> {
        Some(&self.lot_origins.as_ref()?[id.slot()].0)
    }

    /// Returns the number of the group to which a planned lot belongs.
    ///
    /// Lots with the same number belong together. Do not use the split index for this.
    /// `None` only if the snapshot has no history. Otherwise each lot has a group,
    /// also if it is the only lot in it.
    ///
    /// # Panics
    /// Panics if the snapshot has a history and the run has no such lot.
    pub fn lot_group_id(&self, id: PlannedOrderId) -> Option<LotGroupId> {
        Some(self.lot_origins.as_ref()?[id.slot()].1)
    }

    /// Returns the earliest need date of each planned lot from the final pegs.
    ///
    /// A lot without a peg has no entry, for example a refill that no need uses.
    /// [due_date](crate::schedule::due_date) takes this date.
    pub fn first_needs(&self) -> BTreeMap<PlannedOrderId, NaiveDate> {
        let mut needs = BTreeMap::new();
        for peg in self.peggings.iter() {
            let Supply::Planned(id) = peg.supply else {
                continue;
            };
            let need = self.requirements[peg.requirement_id.slot()].need_date;
            needs
                .entry(id)
                .and_modify(|first: &mut NaiveDate| *first = need.min(*first))
                .or_insert(need);
        }
        needs
    }

    /// Releases the planned orders after their last batch has been written.
    pub fn release_planned_orders(&mut self) {
        self.planned_orders = Pages::new();
    }

    /// Releases the planned order loads after their last batch has been written.
    pub fn release_planned_order_loads(&mut self) {
        self.planned_order_loads = Vec::new();
    }

    /// Releases the capacity loads after their last batch has been written.
    pub fn release_capacity_loads(&mut self) {
        self.capacity_loads = Vec::new();
    }

    /// Releases the requirement pages after their last batch has been written.
    pub fn release_requirements(&mut self) {
        self.requirements = Pages::new();
    }

    /// Releases the pegs after their last batch has been written.
    pub fn release_peggings(&mut self) {
        self.peggings = Pages::new();
    }

    /// Materializes the result returned by [crate::plan].
    pub fn into_owned(self) -> PlanningResult {
        let mut planned_orders = Vec::with_capacity(self.planned_orders.len());
        for (i, row) in self.planned_orders.into_rows().enumerate() {
            planned_orders.push(row.view(i).into());
        }
        let mut peggings = Vec::with_capacity(self.peggings.len());
        for row in self.peggings.into_rows() {
            peggings.push(row.view().into());
        }
        let mut requirements = Vec::with_capacity(self.requirements.len());
        for (i, row) in self.requirements.into_rows().enumerate() {
            let r = row.view(i);
            requirements.push(Requirement {
                id: r.id,
                node: r.node.clone(),
                demand: r.demand.into_owned(),
                bom_operation_line_id: r.bom_operation_line_id.cloned(),
                enables_supply: r.enables_supply.map(Cow::into_owned),
                parent_requirement_id: r.parent_requirement_id,
                need_date: r.need_date,
                required_qty: r.required_qty,
                covered_on_time_qty: r.covered_on_time_qty,
                covered_late_qty: r.covered_late_qty,
                uncovered_qty: r.uncovered_qty,
                projected_coverage_date: r.projected_coverage_date,
                at_risk: r.at_risk,
            });
        }
        PlanningResult {
            planned_orders,
            requirements,
            peggings,
            actions: self.actions,
            planned_order_loads: self.planned_order_loads,
            capacity_loads: self.capacity_loads,
        }
    }
}

// A planned input's order and optional line determine both typed references.
// Only snapshot demands and phantom paths can have a requirement parent.
#[derive(Debug)]
enum Origin<'a> {
    Planned(NonZeroU64, Option<&'a ExtKey>),
    Other(Box<Details>),
}

#[derive(Debug)]
pub(crate) struct Details {
    // Recorded before snapshot links are resolved. Only phantom children already have a parent.
    pub(crate) original: bool,
    pub(crate) demand: DemandRef,
    line: Option<ExtKey>,
    enabled: Option<EnabledSupply>,
    pub(crate) parent: Option<ReqId>,
}

#[derive(Debug)]
pub(crate) struct Row<'a> {
    pub(crate) node: Arc<PoolNodeKey>,
    origin: Origin<'a>,
    pub(crate) need_date: NaiveDate,
    pub(crate) required_qty: Decimal,
    pub(crate) covered_on_time_qty: Decimal,
    pub(crate) covered_late_qty: Decimal,
    pub(crate) uncovered_qty: Decimal,
    pub(crate) projected_coverage_date: Option<NaiveDate>,
    pub(crate) at_risk: bool,
}

const _: () = assert!(size_of::<Row>() <= 104);

impl<'a> Row<'a> {
    pub(crate) fn new(r: Requirement, node: Arc<PoolNodeKey>, key: &Lineage<'a>) -> Self {
        let origin = match key {
            Lineage::Planned(id, line) => {
                Origin::Planned(*id, line.map(|l| &l.bom_operation_line_id))
            }
            Lineage::Text(_) => Origin::Other(Box::new(Details {
                original: r.parent_requirement_id.is_none(),
                demand: r.demand,
                line: r.bom_operation_line_id,
                enabled: r.enables_supply,
                parent: r.parent_requirement_id,
            })),
        };
        Self {
            node,
            origin,
            need_date: r.need_date,
            required_qty: r.required_qty,
            covered_on_time_qty: r.covered_on_time_qty,
            covered_late_qty: r.covered_late_qty,
            uncovered_qty: r.uncovered_qty,
            projected_coverage_date: r.projected_coverage_date,
            at_risk: r.at_risk,
        }
    }

    pub(crate) fn details(&self) -> Option<&Details> {
        match &self.origin {
            Origin::Other(d) => Some(d),
            _ => None,
        }
    }

    pub(crate) fn set_parent(&mut self, parent: ReqId) {
        if let Origin::Other(d) = &mut self.origin {
            d.parent = Some(parent);
        }
    }

    pub(crate) fn parent(&self) -> Option<ReqId> {
        self.details().and_then(|d| d.parent)
    }

    pub(crate) fn enabled(&self) -> Option<Cow<'_, EnabledSupply>> {
        match &self.origin {
            Origin::Planned(id, _) => Some(Cow::Owned(EnabledSupply::PlannedOrder(
                PlannedOrderId(id.get()),
            ))),
            Origin::Other(d) => d.enabled.as_ref().map(Cow::Borrowed),
        }
    }

    fn view(&self, position: usize) -> RequirementView<'_> {
        let (demand, line) = match &self.origin {
            Origin::Planned(id, line) => {
                let id = PlannedOrderId(id.get());
                let demand = if line.is_some() {
                    DemandRef::PlannedWorkOrder(id)
                } else {
                    DemandRef::PlannedTransferOrder(id)
                };
                (Cow::Owned(demand), *line)
            }
            Origin::Other(d) => (Cow::Borrowed(&d.demand), d.line.as_ref()),
        };
        RequirementView {
            id: ReqId::from_slot(position),
            node: &self.node,
            demand,
            bom_operation_line_id: line,
            enables_supply: self.enabled(),
            parent_requirement_id: self.parent(),
            need_date: self.need_date,
            required_qty: self.required_qty,
            covered_on_time_qty: self.covered_on_time_qty,
            covered_late_qty: self.covered_late_qty,
            uncovered_qty: self.uncovered_qty,
            projected_coverage_date: self.projected_coverage_date,
            at_risk: self.at_risk,
        }
    }
}

/// A requirement borrowing the external keys of either result representation.
#[derive(Debug, Serialize)]
pub struct RequirementView<'a> {
    /// Run-local key referenced by pegs, children and actions.
    pub id: ReqId,
    /// Item, consuming site and ownership pool.
    pub node: &'a PoolNodeKey,
    /// Demand type and external or planned order key.
    pub demand: Cow<'a, DemandRef>,
    /// BOM input line retained for lineage and firming.
    pub bom_operation_line_id: Option<&'a ExtKey>,
    /// Supply type and key dependent on this need, if any.
    pub enables_supply: Option<Cow<'a, EnabledSupply>>,
    /// Parent need retained through expansion.
    pub parent_requirement_id: Option<ReqId>,
    /// Date by which the item must be usable.
    pub need_date: NaiveDate,
    /// Total required quantity in family base units.
    pub required_qty: Decimal,
    /// Quantity covered by known supply on or before need.
    pub covered_on_time_qty: Decimal,
    /// Quantity covered by known supply after need.
    pub covered_late_qty: Decimal,
    /// Unassigned quantity plus all uncertain assignments.
    pub uncovered_qty: Decimal,
    /// Full coverage date, unknown when any quantity remains uncovered.
    pub projected_coverage_date: Option<NaiveDate>,
    /// Whether this need is at risk of missing its date.
    pub at_risk: bool,
}

impl<'a> From<&'a Requirement> for RequirementView<'a> {
    fn from(r: &'a Requirement) -> Self {
        Self {
            id: r.id,
            node: &r.node,
            demand: Cow::Borrowed(&r.demand),
            bom_operation_line_id: r.bom_operation_line_id.as_ref(),
            enables_supply: r.enables_supply.as_ref().map(Cow::Borrowed),
            parent_requirement_id: r.parent_requirement_id,
            need_date: r.need_date,
            required_qty: r.required_qty,
            covered_on_time_qty: r.covered_on_time_qty,
            covered_late_qty: r.covered_late_qty,
            uncovered_qty: r.uncovered_qty,
            projected_coverage_date: r.projected_coverage_date,
            at_risk: r.at_risk,
        }
    }
}
