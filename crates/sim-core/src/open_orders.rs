//! Orders that were open before the start: transfers, work orders and firm planned orders.
//!
//! They become the same records as the orders that the simulation releases itself. What is
//! done stays done: only the open units and the open parts are left. The value of the units
//! on their way and of the finished work is at standard cost.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{
    EnabledSupply, ExtKey, ItemSource, NodeKey, OrderType, PlanningSnapshot, PoolNodeKey,
    SourceType, SupplyOccurrence, SupplyType, qty, sources_for,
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
    /// Forward forecast calculated from the postings at trial start.
    pub work: Option<mrp_core::open_job::Work>,
    /// Frozen operation yields of a firm order.
    pub frozen: Vec<Decimal>,
    /// IDs of the saved steps in order.
    pub frozen_ids: Vec<ExtKey>,
    /// Firm component percentages by line.
    pub frozen_parts: BTreeMap<ExtKey, Decimal>,
    /// Whether the scheduler sees work or material consumption before the trial.
    pub started: bool,
    /// Valid booked days by BOM operation for work without a slot.
    pub stored: BTreeMap<ExtKey, mrp_core::StoredOperation>,
    /// The last published slots by operation number.
    pub scheduled: BTreeMap<i32, PublishedSlot>,
    /// BOM revision, if the order names one.
    pub bom_revision_id: Option<ExtKey>,
    /// Date on which the order must be complete, if it has one.
    pub due_date: Option<NaiveDate>,
    /// Base units started, also those that are built or lost.
    pub start_qty: Decimal,
    /// Base units that the order lost, if it has the operations and the parts of the BOM and only
    /// its built and lost units are known. The other units then start at the first operation.
    pub from_bom: Option<Decimal>,
    /// Operations in route order.
    pub operations: Vec<OperationProgress>,
    /// Parts of all operations.
    pub parts: Vec<PartProgress>,
}

/// The slot of an operation at the start of a simulation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedSlot {
    /// Local start date, even before the trial clock.
    pub start_date: NaiveDate,
    /// Start relative to the start of the trial.
    pub start: SchedTime,
    /// Finish in the same clock.
    pub end: SchedTime,
    /// Seconds by local date.
    pub days: BTreeMap<NaiveDate, i64>,
}

/// One operation of an open work order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationProgress {
    /// Yield of the open operation, or 100 after completion.
    pub operation_yield_pct: Decimal,
    /// Posted loss of an open operation, in base units.
    pub posted_loss: Decimal,
    /// Number of the line in the order.
    pub line_number: i32,
    /// Operation of the BOM, if known.
    pub bom_operation_id: Option<ExtKey>,
    /// Completed units reported by executions.
    pub completed: Decimal,
    /// The operation has ended.
    pub finished: bool,
    /// Whether it is over without work, because somebody bypassed or canceled it.
    pub skipped: bool,
    /// What the order has in another way than the BOM, for example its run rate.
    pub difference: Option<String>,
}

/// One part of an open work order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartProgress {
    /// Stored quantities of a converted part.
    pub stored: Option<mrp_core::open_job::Part>,
    /// Component yield copied at conversion.
    pub component_yield_pct: Decimal,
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
    /// Base units that the order still takes.
    pub open_qty: Decimal,
    /// Base units that the order took.
    pub used_qty: Decimal,
    /// Base units for all units started.
    pub total_qty: Decimal,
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

/// The open orders that did not become a part of the factory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotLoaded {
    /// Orders that cannot start. A run must not start with one of them.
    pub faults: Vec<OpenOrderFault>,
    /// Work orders without a unit to make, because the other units are built or lost.
    pub complete: Vec<ExtKey>,
}

/// A part of a BOM with its path through the phantoms.
struct Leaf<'a> {
    item: &'a ExtKey,
    operation: usize,
    lines: Vec<&'a ExtKey>,
}

// The same leaf can occur through several phantoms.
type FirmParts<'a> = BTreeMap<(&'a ExtKey, &'a ExtKey, &'a ExtKey), VecDeque<Decimal>>;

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
    /// `progress` has the open work orders by their key. Returns the orders that are not in the
    /// factory now.
    ///
    /// # Errors
    ///
    /// Returns an error if the data does not fit the factory or a number is out of range.
    pub fn load_open_orders(
        &mut self,
        factory: &FactoryData,
        basis: &CostBasis,
        progress: &BTreeMap<ExtKey, WorkProgress>,
    ) -> Result<NotLoaded, SimError> {
        let orders = std::mem::take(&mut self.open_orders);
        let lines = std::mem::take(&mut self.snapshot.demands);
        let mut firm_parts = FirmParts::new();
        for line in &lines {
            if let (Some(EnabledSupply::FirmPlannedOrder(id)), Some(bom_line)) =
                (&line.enables_supply, &line.bom_operation_line_id)
            {
                firm_parts
                    .entry((id, bom_line, &line.node.item_id))
                    .or_default()
                    .push_back(line.quantity);
            }
        }
        if orders.is_empty() {
            return Ok(NotLoaded::default());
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
        let mut left = NotLoaded::default();
        for row in &orders {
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
                    let order = progress.get(&row.id);
                    let known = order.is_some_and(|order| {
                        order.from_bom.is_some() || !order.operations.is_empty()
                    });
                    let found = if row.supply_type == SupplyType::WorkOrder && !known {
                        Err("it has no operations".to_owned())
                    } else {
                        loader.job(row, order, &mut firm_parts)?
                    };
                    found.map(|order| match order {
                        Some(order) => jobs.push((key, order)),
                        None => left.complete.push(row.id.clone()),
                    })
                }
            };
            if let Err(reason) = result {
                left.faults.push(OpenOrderFault {
                    supply_type: row.supply_type,
                    id: row.id.clone(),
                    reason,
                });
            }
        }
        self.opening.transfers = transfers;
        self.opening.ordered = ordered;
        self.opening.jobs = jobs;
        Ok(left)
    }
}

impl<'a> Loader<'a> {
    // The preferred one of the sources that fit, with the rule of the planners for its dates.
    fn source(
        &self,
        item: &ExtKey,
        site: &ExtKey,
        fits: impl Fn(&ItemSource) -> bool,
    ) -> Option<&'a ItemSource> {
        let rows = self.snapshot.sources.iter();
        let rows: Vec<_> = rows
            .filter(|row| row.item_id == *item && row.site_location_id == *site && fits(row))
            .collect();
        let (_, valid) = sources_for(&rows, self.snapshot.snapshot_date, self.snapshot);
        valid.into_iter().min_by_key(|row| (row.priority, &row.id))
    }

    // The source gives the cost of the goods and the origin.
    fn lane(&self, row: &SupplyOccurrence) -> Result<(ExtKey, ExtKey), String> {
        let origin = row.src_site_location_id.clone();
        let origin = origin.ok_or_else(|| "it has no origin site".to_owned())?;
        let (item, site) = (&row.node.item_id, &row.node.site_location_id);
        let source = self.source(item, site, |source| {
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
        let promised = date;
        let date = promised.max(clock.start_date());
        // After the calendars, the goods never arrive in the run.
        let arrival_at = match clock.day(date) {
            Ok(_) => clock.cutoff(&row.node.site_location_id, date)?,
            Err(_) => clock.end_at(),
        };
        let overdue_s = date.signed_duration_since(promised).num_seconds();
        Ok(Ok(Transfer {
            scheduled: row.start_date.zip(row.fixed_receipt_date),
            mrp_dates: row.mrp_dates,
            count: 0,
            item_source_id,
            origin_site_location_id,
            node: Arc::new(row.node.clone()),
            quantity: row.remaining_qty,
            dispatched_at: SchedTime(0),
            first_promised_at: SchedTime(arrival_at.0 - overdue_s),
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
                mrp_dates: row.mrp_dates,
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

    // A firm order has no progress. Match its saved quantities to the current BOM.
    // Returns nothing for an order without a unit to make.
    fn job(
        &self,
        row: &'a SupplyOccurrence,
        order: Option<&WorkProgress>,
        firm_parts: &mut FirmParts<'a>,
    ) -> Loaded<Option<Job>> {
        let firm = WorkProgress::default();
        let order = order.unwrap_or(&firm);
        let Some(receipt_date) = row.fixed_receipt_date else {
            return Ok(Err("it has no completion date".into()));
        };
        let node = &row.node;
        let source = self.source(&node.item_id, &node.site_location_id, |source| {
            source.source_type == SourceType::Make
                && source.bom_revision_id.is_some()
                && match &row.item_source_id {
                    Some(id) => source.id == *id,
                    None => row.bom_id.is_none() || source.bom_id == row.bom_id,
                }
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
        let mut good = row.remaining_qty;
        let mut total = good + row.received_qty;
        let mut started = row.start_qty.unwrap_or(total);
        if let Some(lost) = order.from_bom {
            // The order started the units of a new order of MRP. A loss above the expected one
            // makes the order smaller, as in the factory.
            started = source.starts_for(total)?.units() - lost;
            total = total.min(started);
            good = total - row.received_qty;
            if good <= Decimal::ZERO {
                return Ok(Ok(None));
            }
        }
        let calculated;
        let work = if let Some(work) = &order.work {
            good = work.good;
            work
        } else {
            calculated = mrp_core::open_job::Facts {
                started: if order.operations.is_empty() {
                    started
                } else {
                    order.start_qty
                },
                promised: total,
                built: row.received_qty,
                rate: Decimal::ONE,
                whole: whole(&node.item_id),
                steps: order
                    .operations
                    .iter()
                    .map(|o| mrp_core::open_job::Posting {
                        yield_pct: o.operation_yield_pct,
                        completed: o.completed,
                        scrap: o.posted_loss,
                        finished: o.finished || o.skipped,
                        target: None,
                    })
                    .collect(),
            }
            .forecast()?;
            &calculated
        };
        let exact = if let Some(step) = work.steps.first() {
            step.units
        } else {
            qty::remaining_work(started, good, total)?
        };
        let units = if whole(&node.item_id) {
            exact.ceil()
        } else {
            exact
        };
        let is_firm = order.operations.is_empty();
        let frozen = row.supply_type == SupplyType::FirmPlannedOrder;
        if !order.frozen_ids.is_empty()
            && order
                .frozen_ids
                .iter()
                .map(|id| &id.0)
                .ne(route.iter().map(|op| &op.op_id.0))
        {
            return Ok(Err("its BOM route changed after planning".into()));
        }
        let pct = |i: usize| {
            order
                .operations
                .get(i)
                .map(|o| o.operation_yield_pct)
                .or_else(|| order.frozen.get(i).copied())
                .or_else(|| {
                    if frozen {
                        None
                    } else {
                        source.operation_yields.get(i).copied()
                    }
                })
                .unwrap_or(Decimal::ONE_HUNDRED)
        };
        let posted = |i: usize| {
            order.operations.get(i).map_or(Decimal::ZERO, |o| {
                if total == good {
                    o.posted_loss
                } else {
                    o.posted_loss * good / total
                }
            })
        };
        let input = |n, index: usize| {
            work.steps.get(index).map_or_else(
                || qty::expected_units(n, (0..index).map(|i| (pct(i), posted(i)))),
                |step| step.units,
            )
        };
        let done = |index: usize| {
            work.steps
                .get(index)
                .map_or(Decimal::ZERO, |step| step.done)
        };
        if !is_firm {
            let mut last = None;
            for (index, step) in order.operations.iter().enumerate() {
                let number = step.line_number;
                let same = route.get(index).is_some_and(|known| {
                    let id = step.bom_operation_id.as_ref();
                    id.is_some_and(|id| known.op_id.0 == id.0)
                });
                if !same {
                    return Ok(Err(format!(
                        "its operation {number} is not the one of the BOM"
                    )));
                }
                if step.skipped {
                    continue;
                }
                if let Some(difference) = &step.difference {
                    return Ok(Err(format!(
                        "its operation {number} has {difference} than the BOM"
                    )));
                }
                if last
                    .replace(if step.finished {
                        order.start_qty
                    } else {
                        step.completed
                    })
                    .is_some_and(|last| step.completed > last)
                {
                    return Ok(Err(format!(
                        "its operation {number} is ahead of the one before it"
                    )));
                }
            }
            if order.operations.len() != route.len() {
                return Ok(Err("it does not have all operations of the BOM".into()));
            }
            if work.steps.iter().all(|row| row.open.is_zero()) {
                return Ok(Err(
                    "no operation is open. Post the units or close the order".into(),
                ));
            }
        }
        // Earlier operations are over. The next one takes what they did not take.
        let first = work.steps.iter().position(|s| !s.open.is_zero());
        let first = first.unwrap_or(0);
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
            let names = &self.factory.names.items;
            let name = names.get(leaf.item).map_or(leaf.item.0.as_str(), |n| n);
            if part.is_none() && !is_firm {
                return Ok(Err(format!("it does not have the part {name} of the BOM")));
            }
            let path: Vec<Arc<str>> = leaf.lines.iter().map(|id| self.line_key(id)).collect();
            let position = part.map_or(leaf.operation, |line| line.operation);
            let at_operation = input(units, position);
            let saved = leaf
                .lines
                .last()
                .and_then(|line| firm_parts.get_mut(&(&row.id, *line, leaf.item)))
                .and_then(VecDeque::pop_front);
            // A firm line already includes all losses up to this operation.
            let stored = saved
                .map(|expected| mrp_core::open_job::Part {
                    expected,
                    used: Decimal::ZERO,
                    ratio: None,
                    per_unit: None,
                    line_rate: Decimal::ONE,
                    pct: Decimal::ONE_HUNDRED,
                    whole: whole(leaf.item),
                })
                .or_else(|| part.and_then(|p| p.stored));
            let start = if saved.is_some() {
                at_operation
            } else {
                order.start_qty
            };
            let mut part_use = if let Some(stored) = stored {
                let (numerator, denominator) = stored.factors(start);
                crate::engine::PartUse {
                    numerator,
                    denominator,
                    yield_factor: stored.pct / Decimal::ONE_HUNDRED,
                }
            } else {
                let mut factors = self.shop.part_use(&source.id, &path)?;
                if path.len() == 1
                    && let Some(line) = part
                {
                    factors.yield_factor = line.component_yield_pct / Decimal::ONE_HUNDRED;
                }
                factors
            };
            if frozen && stored.is_none() {
                part_use.yield_factor = leaf
                    .lines
                    .iter()
                    .map(|id| {
                        order
                            .frozen_parts
                            .get(*id)
                            .copied()
                            .unwrap_or(Decimal::ONE_HUNDRED)
                            / Decimal::ONE_HUNDRED
                    })
                    .product();
            }
            let planned = if let Some(stored) = stored {
                stored.gross(start, at_operation)
            } else {
                part_use.need(at_operation, whole(leaf.item))?
            };
            let needed = part.map_or(planned, |part| part.open_qty);
            let mut before = Decimal::ZERO;
            if let Some(part) = part {
                let at_step = work
                    .steps
                    .get(position)
                    .map_or(order.start_qty, |s| s.material_input);
                let total = if let Some(stored) = part.stored {
                    stored.gross(order.start_qty, at_step)
                } else {
                    part_use.need(at_step, whole(leaf.item))?
                };
                let own = if whole(leaf.item) {
                    part.total_qty.ceil()
                } else {
                    part.total_qty
                };
                // The quantity of a line can have fewer decimal places than the BOM.
                let limit = (total / Decimal::ONE_THOUSAND).max(Decimal::new(2, 6));
                if part.stored.is_none() && !needed.is_zero() && (own - total).abs() > limit {
                    return Ok(Err(format!(
                        "its part {name} has another need than in the BOM"
                    )));
                }
                // The built and the lost units used their parts first.
                let left = part.used_qty - (total - planned).max(Decimal::ZERO);
                before = left.min(planned - needed).max(Decimal::ZERO);
            }
            let own = PoolNodeKey {
                item_id: leaf.item.clone(),
                ..node.clone()
            };
            lines.push(JobLine {
                factors: Some(part_use),
                node: Arc::new(part.map_or(own, |part| part.node.clone())),
                operation: part
                    .map_or(leaf.operation, |part| part.operation)
                    .max(first),
                path,
                need_date: part.map_or(release_date, |part| part.need_date),
                planned: planned.max(needed),
                needed,
                before,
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
            // The rest of a unit that is rounded up is no work of the past.
            let mut before = step.clone();
            before.remaining_qty = if order.operations.get(index).is_some_and(|o| o.skipped) {
                Decimal::ZERO
            } else {
                done_qty
            };
            let status = if index < first {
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
            let slot = order.scheduled.get(&step.line_number);
            operations.push(JobOperation {
                opening: work.steps.get(index).copied(),
                operation_yield_pct: Some(pct(index)),
                posted_loss: posted(index),
                scrapped: Decimal::ZERO,
                published_start: slot.map(|s| s.start_date),
                scheduled_start_at: slot.map(|s| s.start),
                scheduled_end_at: slot.map(|s| s.end),
                scheduled: slot.map(|s| s.days.clone()).unwrap_or_default(),
                before_s: if before.remaining_qty.is_zero() {
                    (0, 0)
                } else {
                    let run_s = sched_core::run_s(&row.durable_key, &before, Decimal::ONE)?;
                    // An operation in progress makes its setup again.
                    let is_over = done_qty >= input(units, index);
                    (if is_over { step.base_setup_s } else { 0 }, run_s)
                },
                done_qty,
                status,
            });
        }
        Ok(Ok(Some(Job {
            mrp_dates: row.mrp_dates,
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
            started_before: row.started || order.started,
            booked: self
                .snapshot
                .capacity
                .as_ref()
                .filter(|_| !order.stored.is_empty())
                .and_then(|capacity| capacity.routes.get(revision))
                .map(|steps| {
                    steps
                        .iter()
                        .map(|step| crate::world::BookedOperation {
                            work_center_id: step.work_center_id.clone(),
                            days: order
                                .stored
                                .get(&step.bom_operation_id)
                                .map(|op| op.days.clone())
                                .unwrap_or_default(),
                        })
                        .collect()
                }),
            due_at: self
                .factory
                .clock
                .midnight(order.due_date.unwrap_or(receipt_date)),
            operations,
            lines,
        })))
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
                let next = self.source(&node.item_id, &node.site_location_id, |row| {
                    row.source_type == SourceType::Make && row.bom_revision_id.is_some()
                });
                let next = next.and_then(|row| row.bom_revision_id.as_ref());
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
