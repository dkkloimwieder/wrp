//! Orders that were open before the start: transfers, work orders and firm planned orders.
//!
//! They become the same records as the orders that the simulation releases itself. What is
//! done stays done: only the open units and the open parts are left. The value of the units
//! on their way and of the finished work is at standard cost.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{
    ExtKey, ItemSource, NodeKey, OrderType, PlanningSnapshot, PoolNodeKey, SourceType,
    SupplyOccurrence, SupplyType, qty,
};
use rust_decimal::Decimal;
use sched_core::SchedTime;

use crate::SimError;
use crate::basis::CostBasis;
use crate::input::{FactoryData, PlanningInputs};
use crate::shop::Shop;
use crate::world::{
    Job, JobLine, JobOperation, OperationRun, OperationStatus, OrderedTransfer, Transfer,
};

/// What the planning data does not say about an open work order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkProgress {
    /// BOM revision, if the order names one.
    pub bom_revision_id: Option<ExtKey>,
    /// Date on which the order must be complete, if it has one.
    pub due_date: Option<NaiveDate>,
    /// Operations in route order. Empty means the route and the parts of the BOM.
    pub operations: Vec<OperationProgress>,
    /// Parts of all operations.
    pub parts: Vec<PartProgress>,
}

/// One operation of an open work order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationProgress {
    /// Number of the line in the order.
    pub line_number: i32,
    /// Operation of the BOM, if known.
    pub bom_operation_id: Option<ExtKey>,
    /// Base units that the operation still works on. Zero means that it is finished.
    pub open_qty: Decimal,
}

/// One part of an open work order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartProgress {
    /// Number of the item.
    pub item: String,
    /// Item, site and pool of the part.
    pub node: PoolNodeKey,
    /// Position of its operation in the order.
    pub operation: usize,
    /// BOM line. A part of a phantom has none.
    pub bom_operation_line_id: Option<ExtKey>,
    /// Date on which the order needs the part.
    pub need_date: NaiveDate,
    /// Base units that the order still takes. Zero means that it has the part.
    pub open_qty: Decimal,
}

/// An order from before the start that the simulation cannot use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenOrderFault {
    /// Type of the order in the planning data.
    pub supply_type: SupplyType,
    /// Key of the work order, the transfer line or the firm planned order.
    pub id: ExtKey,
    /// Why, as the end of a sentence.
    pub reason: String,
}

/// A part of a BOM with its path through the phantoms.
struct Leaf<'a> {
    item: &'a ExtKey,
    operation: usize,
    lines: Vec<&'a ExtKey>,
}

struct Loader<'a> {
    snapshot: &'a PlanningSnapshot,
    factory: &'a FactoryData,
    basis: &'a CostBasis,
    shop: Shop<'a>,
    phantoms: BTreeSet<(&'a ExtKey, &'a ExtKey)>,
}

type Loaded<T> = Result<Result<T, String>, SimError>;

impl PlanningInputs {
    /// Puts the open orders of the planning data into the state of the factory.
    ///
    /// `progress` has the open work orders by their key. Returns each order that cannot
    /// start, with its reason. A run must not start with one of them.
    ///
    /// # Errors
    ///
    /// Returns an error if the data does not fit the factory or a number is out of range.
    pub fn load_open_orders(
        &mut self,
        factory: &FactoryData,
        basis: &CostBasis,
        progress: &BTreeMap<ExtKey, WorkProgress>,
    ) -> Result<Vec<OpenOrderFault>, SimError> {
        let orders = std::mem::take(&mut self.open_orders);
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        let policies = self.snapshot.policies.iter();
        let loader = Loader {
            snapshot: &self.snapshot,
            factory,
            basis,
            shop: Shop::new(factory, self)?,
            phantoms: policies
                .filter(|row| row.phantom)
                .map(|row| (&row.item_id, &row.site_location_id))
                .collect(),
        };
        let (mut transfers, mut ordered, mut jobs) = (Vec::new(), Vec::new(), Vec::new());
        let mut faults = Vec::new();
        for row in &orders {
            let firm = WorkProgress::default();
            let key = row.durable_key.clone();
            let result = match (row.supply_type, row.firm_planned_order_type) {
                (SupplyType::TransferInTransit, _) => {
                    let found = loader.moving(row)?;
                    found.map(|order| transfers.push((key, order)))
                }
                (SupplyType::TransferAwaitingDispatch, _)
                | (SupplyType::FirmPlannedOrder, Some(OrderType::Transfer)) => {
                    let found = loader.waiting(row)?;
                    found.map(|order| ordered.push((key, order)))
                }
                _ => {
                    let found = loader.job(row, progress.get(&row.id).unwrap_or(&firm))?;
                    found.map(|order| jobs.push((key, order)))
                }
            };
            if let Err(reason) = result {
                faults.push(OpenOrderFault {
                    supply_type: row.supply_type,
                    id: row.id.clone(),
                    reason,
                });
            }
        }
        self.opening.transfers = transfers;
        self.opening.ordered = ordered;
        self.opening.jobs = jobs;
        Ok(faults)
    }
}

impl<'a> Loader<'a> {
    fn sources(&self, item: &ExtKey, site: &ExtKey) -> impl Iterator<Item = &'a ItemSource> {
        let (item, site) = (item.clone(), site.clone());
        let mut rows: Vec<_> = self
            .snapshot
            .sources
            .iter()
            .filter(|row| row.active && row.item_id == item && row.site_location_id == site)
            .collect();
        rows.sort_by_key(|row| (row.priority, &row.id));
        rows.into_iter()
    }

    // The source gives the cost of the goods and the origin.
    fn lane(&self, row: &SupplyOccurrence) -> Result<(ExtKey, ExtKey), String> {
        let origin = row.src_site_location_id.clone();
        let origin = origin.ok_or_else(|| "it has no origin site".to_owned())?;
        let mut sources = self.sources(&row.node.item_id, &row.node.site_location_id);
        let source = sources.find(|source| {
            source.source_type == SourceType::Transfer
                && source.src_site_location_id.as_ref() == Some(&origin)
        });
        let source = source.ok_or_else(|| "the item has no transfer source from there".to_owned());
        Ok((source?.id.clone(), origin))
    }

    fn moving(&self, row: &SupplyOccurrence) -> Loaded<Transfer> {
        let Some(date) = row.fixed_receipt_date else {
            return Ok(Err("it has no delivery date".into()));
        };
        let (item_source_id, origin_site_location_id) = match self.lane(row) {
            Ok(lane) => lane,
            Err(reason) => return Ok(Err(reason)),
        };
        let clock = &self.factory.clock;
        let date = date.max(clock.start_date());
        // After the calendars, the goods never arrive in the run.
        let arrival_at = match clock.day(date) {
            Ok(_) => clock.cutoff(&row.node.site_location_id, date)?,
            Err(_) => clock.end_at(),
        };
        Ok(Ok(Transfer {
            count: 0,
            item_source_id,
            origin_site_location_id,
            node: Arc::new(row.node.clone()),
            quantity: row.remaining_qty,
            dispatched_at: SchedTime(0),
            promised_arrival_at: arrival_at,
            arrival_at,
            value: self.basis.value_at_standard(&row.node, row.remaining_qty)?,
        }))
    }

    fn waiting(&self, row: &SupplyOccurrence) -> Loaded<OrderedTransfer> {
        let (release_date, receipt_date) = match (row.start_date, row.fixed_receipt_date) {
            (None, _) => return Ok(Err("it has no dispatch date".into())),
            (_, None) => return Ok(Err("it has no delivery date".into())),
            (Some(start), Some(end)) if end < start => {
                return Ok(Err("its delivery is before its dispatch".into()));
            }
            (Some(start), Some(end)) => (start, end),
        };
        Ok(self
            .lane(row)
            .map(|(item_source_id, origin)| OrderedTransfer {
                count: 0,
                item_source_id,
                origin_site_location_id: origin,
                node: Arc::new(row.node.clone()),
                quantity: row.remaining_qty,
                reduced: false,
                release_date,
                receipt_date,
            }))
    }

    fn job(&self, row: &SupplyOccurrence, order: &WorkProgress) -> Loaded<Job> {
        let Some(receipt_date) = row.fixed_receipt_date else {
            return Ok(Err("it has no completion date".into()));
        };
        let node = &row.node;
        let makes = self.sources(&node.item_id, &node.site_location_id);
        let mut makes = makes.filter(|source| source.source_type == SourceType::Make);
        let source = makes.find(|source| match &row.item_source_id {
            Some(id) => source.id == *id,
            None => row.bom_id.is_none() || source.bom_id == row.bom_id,
        });
        let Some((source, revision)) = source.and_then(|s| Some((s, s.bom_revision_id.as_ref()?)))
        else {
            return Ok(Err("the item has no make source with its BOM".into()));
        };
        if order
            .bom_revision_id
            .as_ref()
            .is_some_and(|id| id != revision)
        {
            return Ok(Err(
                "it has another BOM revision than the make source".into()
            ));
        }
        let route = self.shop.route(revision)?;
        let mut leaves = Vec::new();
        if let Err(reason) = self.leaves(revision, None, &mut Vec::new(), &mut leaves) {
            return Ok(Err(reason));
        }
        let whole = |item: &ExtKey| self.factory.whole_items.contains(item);

        // The good units that are left, and the units in work for them.
        let good = row.remaining_qty;
        let total = good + row.received_qty;
        let started = row.start_qty.unwrap_or(total);
        let units = if started == total {
            good
        } else {
            let units = qty::ceil_ratio(good, started, total)?;
            if whole(&node.item_id) {
                units.ceil()
            } else {
                units
            }
        };
        let done = |index: usize| {
            let row = order.operations.get(index);
            row.map_or(Decimal::ZERO, |row| {
                (units - row.open_qty).max(Decimal::ZERO)
            })
        };
        if !order.operations.is_empty() {
            for (index, step) in order.operations.iter().enumerate() {
                let same = route.get(index).is_some_and(|known| {
                    let id = step.bom_operation_id.as_ref();
                    id.is_some_and(|id| known.op_id.0 == id.0)
                });
                if !same {
                    return Ok(Err(format!(
                        "its operation {} is not the one of the BOM",
                        step.line_number
                    )));
                }
                if index > 0 && done(index) > done(index - 1) {
                    return Ok(Err(format!(
                        "its operation {} is ahead of the one before it",
                        step.line_number
                    )));
                }
            }
            if order.operations.len() != route.len() {
                return Ok(Err("it does not have all operations of the BOM".into()));
            }
            if order.operations.iter().all(|row| row.open_qty.is_zero()) {
                return Ok(Err(
                    "all operations are finished. Post the units or close the order".into(),
                ));
            }
        }
        let release_date = row
            .start_date
            .unwrap_or_else(|| self.factory.clock.start_date());
        let mut lines = Vec::with_capacity(leaves.len());
        let mut parts: Vec<_> = order.parts.iter().map(Some).collect();
        for leaf in &leaves {
            let place = parts.iter().position(|part| {
                part.is_some_and(
                    |part| match (&leaf.lines[..], &part.bom_operation_line_id) {
                        ([line], Some(id)) => *line == id,
                        // A conversion can put the part of a phantom at another operation.
                        ([_, ..], None) => leaf.lines.len() > 1 && part.node.item_id == *leaf.item,
                        (lines, Some(id)) => lines.last() == Some(&id),
                        ([], None) => false,
                    },
                )
            });
            let part = place.and_then(|place| parts.get_mut(place)?.take());
            if part.is_none() && !order.operations.is_empty() {
                let names = &self.factory.names.items;
                let name = names.get(leaf.item).map_or(leaf.item.0.as_str(), |n| n);
                return Ok(Err(format!("it does not have the part {name} of the BOM")));
            }
            let path: Vec<Arc<str>> = leaf.lines.iter().map(|id| self.line_key(id)).collect();
            let part_use = self.shop.part_use(&source.id, &path)?;
            let planned = part_use.need(units, whole(leaf.item))?;
            let needed = part.map_or(planned, |part| part.open_qty);
            let own = PoolNodeKey {
                item_id: leaf.item.clone(),
                ..node.clone()
            };
            lines.push(JobLine {
                node: Arc::new(part.map_or(own, |part| part.node.clone())),
                operation: part.map_or(leaf.operation, |part| part.operation),
                path,
                need_date: part.map_or(release_date, |part| part.need_date),
                planned: planned.max(needed),
                needed,
                before: (planned - needed).max(Decimal::ZERO),
                units: if needed.is_zero() {
                    units
                } else {
                    Decimal::ZERO
                },
                taken: needed.is_zero(),
                value: Decimal::ZERO,
            });
        }
        if let Some(part) = parts.into_iter().flatten().next() {
            return Ok(Err(format!(
                "its part {} is not a line of the BOM",
                part.item
            )));
        }
        let mut operations = Vec::with_capacity(route.len());
        for (index, step) in route.iter().enumerate() {
            let done_qty = done(index);
            let mut before = step.clone();
            before.remaining_qty = done_qty;
            let status = if units > Decimal::ZERO && done_qty >= units {
                OperationStatus::Done(OperationRun {
                    station: None,
                    start_at: SchedTime(0),
                    end_at: SchedTime(0),
                    setup_s: 0,
                    run_s: 0,
                    standard_run_s: 0,
                    segments: Vec::new(),
                })
            } else {
                OperationStatus::Waiting
            };
            operations.push(JobOperation {
                before_s: if done_qty.is_zero() {
                    (0, 0)
                } else {
                    let run_s = sched_core::run_s(&row.durable_key, &before, Decimal::ONE)?;
                    // An operation in progress makes its setup again.
                    let is_done = status != OperationStatus::Waiting;
                    (if is_done { step.base_setup_s } else { 0 }, run_s)
                },
                done_qty,
                status,
                ..JobOperation::default()
            });
        }
        Ok(Ok(Job {
            count: 0,
            node: Arc::new(node.clone()),
            item_source_id: source.id.clone(),
            bom_revision_id: revision.clone(),
            start_qty: units,
            planned_start_qty: units,
            quantity: good,
            reduced: false,
            release_date,
            receipt_date,
            wanted_date: row.wanted_date,
            booked: None,
            due_at: self
                .factory
                .clock
                .midnight(order.due_date.unwrap_or(receipt_date)),
            operations,
            lines,
        }))
    }

    fn line_key(&self, id: &ExtKey) -> Arc<str> {
        let line = self.factory.routes.lines.get(id);
        let key = line.map(|line| Arc::clone(&line.durable_key));
        key.filter(|key| !key.is_empty())
            .unwrap_or_else(|| id.0.as_str().into())
    }

    // The parts of a revision. A phantom gives its own parts, as in MRP.
    fn leaves(
        &self,
        revision: &'a ExtKey,
        operation: Option<usize>,
        path: &mut Vec<&'a ExtKey>,
        leaves: &mut Vec<Leaf<'a>>,
    ) -> Result<(), String> {
        let boms = &self.snapshot.boms;
        let bom = boms.iter().find(|bom| bom.id == *revision);
        let bom = bom.ok_or_else(|| "its BOM revision is not valid".to_owned())?;
        for line in &bom.components {
            let (item, id) = (&line.component_item_id, &line.bom_operation_line_id);
            let place = self.factory.routes.lines.get(id).map(|line| line.operation);
            let operation = operation.or(place).unwrap_or(0);
            path.push(id);
            if self.phantoms.contains(&(item, &bom.site_location_id)) {
                let node = NodeKey {
                    item_id: item.clone(),
                    site_location_id: bom.site_location_id.clone(),
                };
                let mut sources = self.sources(&node.item_id, &node.site_location_id);
                let next = sources.find_map(|row| row.bom_revision_id.as_ref());
                let next = next.ok_or_else(|| "a phantom of its BOM has no BOM".to_owned())?;
                self.leaves(next, Some(operation), path, leaves)?;
            } else {
                leaves.push(Leaf {
                    item,
                    operation,
                    lines: path.clone(),
                });
            }
            path.pop();
        }
        Ok(())
    }
}
