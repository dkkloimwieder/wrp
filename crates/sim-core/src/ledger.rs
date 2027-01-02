//! Values of all goods and jobs in one trial.
//!
//! A [Ledger] stands beside the [World]. Each of its methods is one event
//! of the factory: it changes the world and books the money. The carried
//! value uses a moving average for each item and site. The statistics use
//! the standard cost, so a price difference does not look like stock.
//!
//! Every carried value has at most ten decimal places. Then all sums are
//! exact, and nothing is lost between the opening stock and the end.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{PlannedOrderId, PlanningSnapshot, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::{SchedTime, TimeInterval, Trip, material::MaterialScope};

use crate::SimError;
use crate::basis::{CostBasis, MakeBasis, minus, per, plus, round_value, times};
use crate::calendar::SimClock;
use crate::causes::{self, Causes, JobCost, Saved};
use crate::charts::{ChartPlan, Recorder, TrialCharts};
use crate::engine::Observer;
use crate::error;
use crate::ids::{JobId, PurchaseId, SaleId, SupplyKey, TransferId};
use crate::input::Case;
use crate::result::{ItemCost, TrialValues, run_cost};
use crate::stats::{self, Holding, Holdings, Stats};
use crate::stock::{add, subtract};
use crate::vendors::VendorBook;
use crate::world::{Job, OperationRun, OperationStatus, ProcessingLot, Purchase, Transfer, World};

/// Units and carried value of one item at one site, in all pools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Book {
    units: Decimal,
    value: Decimal,
}

/// Carried values since the start of the run, warm-up included.
///
/// Opening stock, purchases, labor and overhead together are equal to the
/// shipped goods, the losses and the [Assets].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    /// Stock at the start.
    pub opening: Decimal,
    /// Goods received from vendors.
    pub purchased: Decimal,
    /// Labor of finished operations.
    pub labor: Decimal,
    /// Overhead of finished operations.
    pub overhead: Decimal,
    /// Goods that sales shipped.
    pub shipped: Decimal,
    /// Cost of jobs without a good unit.
    pub losses: Decimal,
}

/// Carried value of the goods and jobs in the factory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Assets {
    /// Usable stock.
    pub stock: Decimal,
    /// Parts and finished operations of open jobs.
    pub wip: Decimal,
    /// Goods between two sites.
    pub transit: Decimal,
    /// Received goods that are not usable yet.
    pub processing: Decimal,
}

/// Units, cost and differences of one item at one site in the counted days.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ItemTotals {
    /// Good units made, bought and received by transfer.
    pub units: Decimal,
    /// Cost of these units and of the jobs without a good unit.
    pub total_cost: Decimal,
    /// Total cost minus the units at standard cost, by reason.
    pub causes: Causes,
}

impl ItemTotals {
    fn add(&mut self, other: &Self) -> Result<(), SimError> {
        self.units = add(self.units, other.units)?;
        self.total_cost = add(self.total_cost, other.total_cost)?;
        self.causes.add(&other.causes)
    }
}

/// Totals of the items of one trial, or of several trials of one policy.
///
/// It has an entry for each item and site that received units or completed a
/// job in the counted days. The names of these places stay in the
/// [CostBasis]. Use the same one for all calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemSums(BTreeMap<usize, ItemTotals>);

impl ItemSums {
    fn book(&mut self, place: usize, totals: &ItemTotals) -> Result<(), SimError> {
        self.0.entry(place).or_default().add(totals)
    }

    /// Adds another trial.
    ///
    /// Add the trials in their order, because the last of 28 digits can depend
    /// on it. The trial is not needed after this call.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    pub fn add(&mut self, trial: &Self) -> Result<(), SimError> {
        for (place, totals) in &trial.0 {
            self.book(*place, totals)?;
        }
        Ok(())
    }

    /// Returns the totals of an item at a site, in all pools.
    #[must_use]
    pub fn get(&self, basis: &CostBasis, node: &PoolNodeKey) -> Option<&ItemTotals> {
        self.0.get(&basis.position(node).ok()?)
    }

    /// Returns one row for each entry, sorted by item and site.
    ///
    /// The numbers of the policy and of the condition start at 1.
    #[must_use]
    pub fn costs(&self, basis: &CostBasis, case: Case) -> Vec<ItemCost> {
        let (policy_number, condition_number) = case.numbers();
        let rows = self.0.iter();
        rows.map(|(place, totals)| {
            let place = &basis.places()[*place];
            let causes = &totals.causes;
            ItemCost {
                policy_number,
                condition_number,
                item_id: place.node.item_id.clone(),
                site_location_id: place.node.site_location_id.clone(),
                units: totals.units,
                standard_cost: place.standard,
                run_cost: run_cost(totals.total_cost, totals.units),
                cause_lot_size: causes.lot_size,
                cause_run_time: causes.run_time,
                cause_material: causes.material,
                cause_scrap: causes.scrap,
                cause_source: causes.source,
                cause_parts_cost: causes.parts_cost,
            }
        })
        .collect()
    }
}

/// The result of one policy in one trial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialResult {
    /// Values of the report.
    pub values: TrialValues,
    /// Every item that a job, a purchase or a transfer supplied.
    pub items: ItemSums,
    /// What the plan of the charts records, empty without a plan.
    pub charts: TrialCharts,
}

/// Sums over the completed jobs of the counted days.
#[derive(Debug, Clone, Copy, Default)]
struct Jobs {
    output: Decimal,
    at_standard: Decimal,
    losses: Decimal,
    causes: Causes,
}

/// Cost of the work of one operation, rounded as a carried value.
#[derive(Debug, Clone, Copy)]
struct WorkCost {
    setup: (Decimal, Decimal),
    run: (Decimal, Decimal),
}

impl WorkCost {
    fn new(
        make: &MakeBasis,
        operation: usize,
        (setup_s, run_s): (u64, u64),
    ) -> Result<Self, SimError> {
        let rates = make.operations.get(operation).ok_or_else(|| {
            error::invalid_plan(format!("the costs have no operation {}", operation + 1))
        })?;
        Ok(Self {
            setup: rates.value(setup_s)?,
            run: rates.value(run_s)?,
        })
    }

    fn setup(&self) -> Result<Decimal, SimError> {
        add(self.setup.0, self.setup.1)
    }

    fn run(&self) -> Result<Decimal, SimError> {
        add(self.run.0, self.run.1)
    }

    fn total(&self) -> Result<Decimal, SimError> {
        add(self.setup()?, self.run()?)
    }
}

/// The money of one trial.
#[derive(Debug)]
pub struct Ledger<'a> {
    basis: &'a CostBasis,
    // One entry for each place of the basis.
    books: Vec<Book>,
    totals: Totals,
    stats: Stats<'a>,
    items: ItemSums,
    jobs: Jobs,
    source_received: Decimal,
    // Value of the units that jobs lost in the counted days, and the orders that got smaller.
    scrapped_value: Decimal,
    reduced_orders: u32,
    recorder: Option<Recorder<'a>>,
    // Present with a recorder.
    pub(crate) vendors: Option<VendorBook<'a>>,
    pub(crate) scrap_days: Option<Vec<[Decimal; 1]>>,
    pub(crate) plans: Option<Vec<[Decimal; 2]>>,
    pub(crate) supplies: Option<crate::recording::SupplyTrial>,
    pub(crate) costs: Option<Vec<crate::recording::CostDay>>,
    closed: bool,
    // Positions of the sales that were not shipped when the books closed.
    open_sales: BTreeSet<usize>,
    // First date after the extra days, if an error ended them.
    ended_early_on: Option<NaiveDate>,
}

impl<'a> Ledger<'a> {
    pub(crate) fn open_at_end(&self) -> &BTreeSet<usize> {
        &self.open_sales
    }
    /// Opens the books at time zero, with the stock at standard cost.
    ///
    /// # Errors
    ///
    /// Returns invalid start data if an item in stock or on order has no
    /// standard cost, or if an open purchase has no unit cost. Also fails if
    /// a sum is too large.
    pub fn new(basis: &'a CostBasis, world: &World) -> Result<Self, SimError> {
        Self::open(basis, world, None)
    }

    /// Opens the books as [Self::new] does and records the rows of the charts.
    ///
    /// The plan must come from the same basis and from the sales of this world.
    ///
    /// # Errors
    ///
    /// Returns the errors of [Self::new].
    pub fn recording(
        basis: &'a CostBasis,
        world: &World,
        charts: &'a ChartPlan,
    ) -> Result<Self, SimError> {
        Self::open(basis, world, Some(charts))
    }

    fn open(
        basis: &'a CostBasis,
        world: &World,
        charts: Option<&'a ChartPlan>,
    ) -> Result<Self, SimError> {
        let day_ends = charts.map(ChartPlan::day_ends).unwrap_or_default();
        let mut ledger = Self {
            basis,
            books: vec![Book::default(); basis.places().len()],
            totals: Totals::default(),
            stats: Stats::new(basis, day_ends),
            items: ItemSums::default(),
            jobs: Jobs::default(),
            source_received: Decimal::ZERO,
            scrapped_value: Decimal::ZERO,
            reduced_orders: 0,
            recorder: charts.map(|plan| Recorder::new(plan, basis)),
            plans: None,
            supplies: None,
            costs: None,
            scrap_days: None,
            vendors: charts.map(|_| VendorBook::new(basis)),
            closed: false,
            open_sales: BTreeSet::new(),
            ended_early_on: None,
        };
        let mut opening = BTreeMap::<_, Decimal>::new();
        for (node, balance) in world.stock().iter() {
            let units = opening.entry(basis.position(node)?).or_default();
            *units = add(*units, balance.usable())?;
        }
        for (place, units) in opening {
            let value = ledger.at_standard(place, units)?;
            ledger.put(place, units, value)?;
            ledger.totals.opening = add(ledger.totals.opening, value)?;
        }
        for purchase in world.purchases().values() {
            basis.position(&purchase.node)?;
            basis.price(purchase)?;
        }
        for transfer in world.transfers().values() {
            ledger.hold(Holding::Transit, &transfer.node, transfer.quantity)?;
            ledger.totals.opening = add(ledger.totals.opening, transfer.value)?;
        }
        for job in world.jobs().values() {
            let (cost, held) = ledger.job_cost(job)?;
            ledger.stats.held_mut().change(Holding::Wip, held)?;
            ledger.totals.opening = add(ledger.totals.opening, cost.total()?)?;
        }
        Ok(ledger)
    }

    /// Uses the priorities of these planning inputs for the values of the vendors.
    pub fn choose_vendors(&mut self, snapshot: &PlanningSnapshot) {
        if let Some(vendors) = &mut self.vendors {
            vendors.choose(snapshot);
        }
    }

    /// Returns the carried values since the start.
    pub fn totals(&self) -> &Totals {
        &self.totals
    }

    /// Moves to a second of the run, before its first event.
    ///
    /// The averages and highest values see the factory as it was after all
    /// events of the previous second. A second call at the same time changes
    /// nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the time runs back.
    pub fn advance(&mut self, now: SchedTime) -> Result<(), SimError> {
        self.stats.advance(now)
    }

    fn standard(&self, place: usize) -> Decimal {
        self.basis.places()[place].standard
    }

    fn at_standard(&self, place: usize, units: Decimal) -> Result<Decimal, SimError> {
        Ok(round_value(times(units, self.standard(place))?))
    }

    fn put(&mut self, place: usize, units: Decimal, value: Decimal) -> Result<(), SimError> {
        let book = &mut self.books[place];
        let before = book.units;
        book.units = add(before, units)?;
        book.value = add(book.value, value)?;
        self.restate(place, before)
    }

    // Takes units at their average cost. The last units take the whole value.
    fn take(&mut self, node: &PoolNodeKey, units: Decimal) -> Result<Decimal, SimError> {
        let place = self.basis.position(node)?;
        let book = &mut self.books[place];
        assert!(
            units <= book.units,
            "the ledger has {} units of {node:?}, not {units}",
            book.units
        );
        let value = if units == book.units {
            book.value
        } else {
            round_value(per(times(book.value, units)?, book.units)?)
        };
        let before = book.units;
        book.units = subtract(before, units)?;
        book.value = subtract(book.value, value)?;
        self.restate(place, before)?;
        Ok(value)
    }

    // The difference of two rounded values leaves no rest when the stock is empty.
    fn restate(&mut self, place: usize, before: Decimal) -> Result<(), SimError> {
        let units = self.books[place].units;
        let change = subtract(
            self.at_standard(place, units)?,
            self.at_standard(place, before)?,
        )?;
        if let Some(recorder) = &mut self.recorder {
            recorder.stock(place, before, change, self.stats.now())?;
        }
        let group = self.basis.places()[place].group;
        self.stats.held_mut().change(Holding::Stock(group), change)
    }

    fn hold(
        &mut self,
        holding: Holding,
        node: &PoolNodeKey,
        units: Decimal,
    ) -> Result<(), SimError> {
        let value = self.at_standard(self.basis.position(node)?, units)?;
        self.stats.held_mut().change(holding, value)
    }

    // Goods from a vendor or another site, with the cost of one unit from their source.
    fn supply(&mut self, place: usize, ty: &'static str, totals: &ItemTotals) {
        if let (Some(rows), Some(recorder)) = (&mut self.supplies, &self.recorder) {
            let day = recorder.supply_date(self.stats.now(), ty == "make");
            if rows.book((place, day, ty), totals).is_none() {
                self.supplies = None;
            }
        }
    }

    fn receipt(
        &mut self,
        ty: &'static str,
        node: &PoolNodeKey,
        units: Decimal,
        cost: Decimal,
        value: Decimal,
    ) -> Result<(), SimError> {
        self.hold(Holding::Processing, node, units)?;
        if !self.basis.period().contains_arrival(self.stats.now()) {
            return Ok(());
        }
        let place = self.basis.position(node)?;
        let causes = causes::of_receipt(cost, self.standard(place), units, value)?;
        self.source_received = plus(self.source_received, causes.source)?;
        let totals = ItemTotals {
            units,
            total_cost: value,
            causes,
        };
        self.supply(place, ty, &totals);
        self.items.book(place, &totals)
    }

    /// Places a purchase and counts it for its vendor.
    ///
    /// # Errors
    ///
    /// Returns an error if the item has no cost or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::place_purchase] does.
    pub fn place_purchase(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
        issue_date: NaiveDate,
    ) -> Result<PurchaseId, SimError> {
        let id = world.place_purchase(lot, issue_date);
        if let Some(vendors) = &mut self.vendors {
            let counted = self.basis.period().contains_arrival(self.stats.now());
            vendors.placed(&world.purchases()[&id], counted)?;
        }
        Ok(id)
    }

    /// Receives a purchase at the price of its source.
    ///
    /// # Errors
    ///
    /// Returns an error if the item has no cost or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::receive_purchase] does.
    pub fn receive_purchase(
        &mut self,
        world: &mut World,
        id: PurchaseId,
        usable_at: SchedTime,
    ) -> Result<Purchase, SimError> {
        // For an unknown purchase, the world gives the message.
        let (cost, units) = match world.purchases().get(&id) {
            Some(purchase) => (self.basis.price(purchase)?, purchase.quantity),
            None => Default::default(),
        };
        let value = round_value(times(units, cost)?);
        let purchase = world.receive_purchase(id, usable_at, value)?;
        self.totals.purchased = add(self.totals.purchased, value)?;
        self.receipt("buy", &purchase.node, purchase.quantity, cost, value)?;
        if let Some(vendors) = &mut self.vendors {
            let counted = self.basis.period().contains_arrival(self.stats.now());
            vendors.received(&purchase, (cost, value), counted)?;
        }
        Ok(purchase)
    }

    /// Sends an ordered transfer, which carries the average cost of its goods.
    ///
    /// # Errors
    ///
    /// Returns an error if an item has no cost or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::dispatch] does.
    pub fn dispatch(
        &mut self,
        world: &mut World,
        id: TransferId,
        trip: Trip,
    ) -> Result<(), SimError> {
        world.dispatch(id, trip, |node, units| self.take(node, units))?;
        let transfer = &world.transfers()[&id];
        self.hold(Holding::Transit, &transfer.node, transfer.quantity)
    }

    /// Receives a transfer with its value.
    ///
    /// # Errors
    ///
    /// Returns an error if the source has no cost or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::receive_transfer] does.
    pub fn receive_transfer(
        &mut self,
        world: &mut World,
        id: TransferId,
        usable_at: SchedTime,
    ) -> Result<Transfer, SimError> {
        let transfer = world.receive_transfer(id, usable_at)?;
        let Transfer {
            node,
            quantity,
            value,
            item_source_id,
            ..
        } = &transfer;
        let cost = self.basis.source(item_source_id)?.cost;
        self.hold(Holding::Transit, node, -*quantity)?;
        self.receipt("transfer", node, *quantity, cost, *value)?;
        Ok(transfer)
    }

    /// Makes goods in processing usable. Their value joins the average.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::release] does.
    pub fn release(
        &mut self,
        world: &mut World,
        supply: SupplyKey,
    ) -> Result<ProcessingLot, SimError> {
        let lot = world.release(supply)?;
        self.hold(Holding::Processing, &lot.node, -lot.quantity)?;
        self.put(self.basis.position(&lot.node)?, lot.quantity, lot.value)?;
        Ok(lot)
    }

    /// Takes the parts of an operation at their average cost and returns their lines.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::take_parts] does.
    pub fn take_parts(
        &mut self,
        world: &mut World,
        id: JobId,
        operation: usize,
        scope: MaterialScope,
    ) -> Result<Vec<usize>, SimError> {
        let taken = world.take_parts(id, operation, scope, |node, units| self.take(node, units))?;
        if let Some(job) = world.jobs().get(&id) {
            for line in &taken {
                let line = &job.lines[*line];
                self.hold(Holding::Wip, &line.node, line.needed)?;
            }
        }
        Ok(taken)
    }

    /// Ends an operation and adds its hours to the job.
    ///
    /// The segments of its [OperationRun] give the hours of the report.
    ///
    /// # Errors
    ///
    /// Returns an error if the source has no cost for this operation or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::end_operation] does.
    pub fn end_operation(
        &mut self,
        world: &mut World,
        id: JobId,
        operation: usize,
    ) -> Result<(), SimError> {
        world.end_operation(id, operation);
        let job = &world.jobs()[&id];
        let OperationStatus::Done(run) = &job.operations[operation].status else {
            unreachable!("the world has just ended operation {operation} of {id:?}")
        };
        let (_, make) = self.basis.make(&job.item_source_id)?;
        let cost = WorkCost::new(make, operation, (run.setup_s, run.run_s))?;
        self.totals.labor = add(self.totals.labor, add(cost.setup.0, cost.run.0)?)?;
        self.totals.overhead = add(self.totals.overhead, add(cost.setup.1, cost.run.1)?)?;
        self.stats.held_mut().change(Holding::Wip, cost.total()?)?;
        self.count_work(make.operations[operation].work_center, run)
    }

    // Counts the hours of an operation for the report and for the charts.
    fn count_work(&mut self, center: usize, run: &OperationRun) -> Result<(), SimError> {
        self.stats.work(center, &run.segments);
        match &mut self.recorder {
            Some(recorder) => recorder.work(center, run),
            None => Ok(()),
        }
    }

    // Everything that the job has used so far, and the value of its parts and work at standard.
    fn job_cost(&self, job: &Job) -> Result<(JobCost, Decimal), SimError> {
        let (_, make) = self.basis.make(&job.item_source_id)?;
        let mut cost = JobCost::default();
        let mut held = Decimal::ZERO;
        for line in &job.lines {
            let place = self.basis.position(&line.node)?;
            // The parts from before the start are at standard cost.
            if !line.before.is_zero() {
                let value = self.at_standard(place, line.before)?;
                let standard = times(line.before, self.standard(place))?;
                cost.parts = add(cost.parts, value)?;
                cost.parts_at_standard = plus(cost.parts_at_standard, standard)?;
                held = add(held, value)?;
            }
            if line.issued.is_zero() {
                continue;
            }
            cost.parts = add(cost.parts, line.value)?;
            cost.parts_at_standard = plus(
                cost.parts_at_standard,
                times(line.issued, self.standard(place))?,
            )?;
            held = add(held, self.at_standard(place, line.issued)?)?;
        }
        for (index, operation) in job.operations.iter().enumerate() {
            let done = match &operation.status {
                OperationStatus::Done(run) => (run.setup_s, run.run_s),
                _ => (0, 0),
            };
            for seconds in [operation.before_s, done] {
                if seconds != (0, 0) {
                    let work = WorkCost::new(make, index, seconds)?;
                    cost.setup = add(cost.setup, work.setup()?)?;
                    cost.run = add(cost.run, work.run()?)?;
                    held = add(held, work.total()?)?;
                }
            }
        }
        Ok((cost, held))
    }

    /// Books the value of units that a job lost. The job must still be open.
    ///
    /// The value has the parts at standard cost and the finished work of these units. It is
    /// only a fact for the report: the money stays in the job, so no other value changes.
    ///
    /// # Errors
    ///
    /// Returns an error if the source has no cost or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the world does not have the job.
    pub fn scrapped(
        &mut self,
        world: &World,
        id: JobId,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        if !self.basis.period().contains_end(self.stats.now()) {
            return Ok(());
        }
        let job = &world.jobs()[&id];
        let (_, make) = self.basis.make(&job.item_source_id)?;
        let mut value = Decimal::ZERO;
        // Units that share a cost at their entrance share it equally.
        let mut add_share = |cost: Decimal, units: Decimal| -> Result<(), SimError> {
            value = plus(value, per(times(quantity, cost)?, units)?)?;
            Ok(())
        };
        for (index, operation) in job.operations.iter().enumerate() {
            let done = match &operation.status {
                OperationStatus::Done(run) => (run.setup_s, run.run_s),
                _ => (0, 0),
            };
            for seconds in [done, operation.before_s] {
                if seconds != (0, 0) {
                    let cost = WorkCost::new(make, index, seconds)?.total()?;
                    add_share(cost, job.units_at(index))?;
                }
            }
        }
        // A line without a need counts as taken, but no unit has a part of it.
        for line in &job.lines {
            let (parts, units) = if !line.units.is_zero() {
                (add(line.issued, line.before)?, line.units)
            } else if !line.before.is_zero() {
                (line.before, job.units_at(line.operation))
            } else {
                continue;
            };
            let place = self.basis.position(&line.node)?;
            add_share(times(parts, self.standard(place))?, units)?;
        }
        self.scrapped_value = add(self.scrapped_value, round_value(value))?;
        if let Some(recorder) = &self.recorder {
            recorder.cost(
                &mut self.scrap_days,
                self.basis.position(&job.node)?,
                self.stats.now(),
                [round_value(value)],
            );
        }
        Ok(())
    }

    /// Counts an order whose quantity fell for the first time.
    pub fn reduced(&mut self) {
        if self.basis.period().contains_end(self.stats.now()) {
            self.reduced_orders += 1;
        }
    }

    // What the operations after a loss did not need. Without a loss this is nothing.
    fn saved(&self, job: &Job, make: &MakeBasis) -> Result<Saved, SimError> {
        let mut saved = Saved::default();
        if job.scrapped().is_zero() {
            return Ok(saved);
        }
        let ran = |index: usize| matches!(job.operations[index].status, OperationStatus::Done(_));
        for (index, rates) in make.operations.iter().enumerate() {
            let units = if ran(index) {
                job.units_at(index)
            } else {
                saved.setup = plus(saved.setup, times(job.start_qty, rates.unit_setup)?)?;
                Decimal::ZERO
            };
            let missing = minus(job.start_qty, units)?;
            saved.run = plus(saved.run, times(missing, rates.unit_run)?)?;
        }
        for line in &job.lines {
            // A random use of zero parts has no units, but the operation can have run.
            let units = if line.units.is_zero() && ran(line.operation) {
                job.units_at(line.operation)
            } else {
                line.units
            };
            let missing = minus(job.start_qty, units)?;
            let standard = self.standard(self.basis.position(&line.node)?);
            let planned = times(times(missing, line.planned)?, standard)?;
            saved.parts = plus(saved.parts, per(planned, job.planned_start_qty)?)?;
        }
        Ok(saved)
    }

    /// Closes a job after its last operation. The good units share its cost.
    ///
    /// Without a good unit the cost is a loss and nothing arrives.
    ///
    /// # Errors
    ///
    /// Returns an error if the source has no cost, if the job has another
    /// number of operations than the costs, or if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::finish_job] does.
    pub fn finish_job(
        &mut self,
        world: &mut World,
        id: JobId,
        good: Decimal,
        usable_at: SchedTime,
    ) -> Result<Job, SimError> {
        // For an unknown job, the world gives the message.
        let (cost, held) = match world.jobs().get(&id) {
            Some(job) => self.job_cost(job)?,
            None => Default::default(),
        };
        let value = cost.total()?;
        let job = world.finish_job(id, good, usable_at, value)?;
        self.stats.held_mut().change(Holding::Wip, -held)?;
        if good.is_zero() {
            self.totals.losses = add(self.totals.losses, value)?;
        } else {
            self.hold(Holding::Processing, &job.node, good)?;
        }

        let (source, make) = self.basis.make(&job.item_source_id)?;
        if make.operations.len() != job.operations.len() {
            return Err(error::invalid_plan(format!(
                "{id:?} has {} operations, but its costs have {}",
                job.operations.len(),
                make.operations.len()
            )));
        }
        if self.basis.period().contains_end(self.stats.now()) {
            let place = self.basis.position(&job.node)?;
            let preferred = self.standard(place);
            let saved = self.saved(&job, make)?;
            let source = (source, make);
            let causes = causes::of_job(source, preferred, job.start_qty, good, &cost, &saved)?;
            let output = times(good, preferred)?;
            let at_standard = cost.at_standard()?;
            if let Some(recorder) = &mut self.recorder {
                let values = [output, at_standard, causes.scrap];
                recorder.job(place, values, self.stats.now())?;
                recorder.cost(
                    &mut self.costs,
                    place,
                    self.stats.now(),
                    [
                        causes.lot_size,
                        causes.run_time,
                        causes.material,
                        causes.source,
                        if good.is_zero() { value } else { Decimal::ZERO },
                    ],
                );
            }
            let jobs = &mut self.jobs;
            jobs.output = plus(jobs.output, output)?;
            jobs.at_standard = plus(jobs.at_standard, at_standard)?;
            jobs.causes.add(&causes)?;
            if good.is_zero() {
                jobs.losses = add(jobs.losses, value)?;
            }
            let totals = ItemTotals {
                units: good,
                total_cost: value,
                causes,
            };
            self.supply(place, "make", &totals);
            self.items.book(place, &totals)?;
        }
        Ok(job)
    }

    /// Ships the full quantity of a sale and returns its value.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [World::ship] does.
    pub fn ship(&mut self, world: &mut World, sale: SaleId) -> Result<Decimal, SimError> {
        let now = self.stats.now();
        let value = world.ship(sale, now, |node, units| self.take(node, units))?;
        self.totals.shipped = add(self.totals.shipped, value)?;
        if let Some(recorder) = &mut self.recorder {
            let order = &world.sales()[sale.0].order;
            let place = self.basis.position(&order.node)?;
            let standard = self.basis.places()[place].standard;
            recorder.shipment(place, times(order.quantity, standard)?, now)?;
        }
        Ok(value)
    }

    /// Stops a station until the end of its repair.
    ///
    /// The elapsed hours count as stop hours. No job pays for them.
    ///
    /// # Panics
    ///
    /// Panics as [World::set_down] does.
    pub fn stop_station(
        &mut self,
        world: &mut World,
        station: &sched_core::ExtKey,
        until: SchedTime,
    ) {
        world.set_down(station, Some(until));
        let centers = self.basis.centers_of(station);
        let repair = TimeInterval {
            start_at: self.stats.now(),
            end_at: until,
        };
        if let Some(recorder) = &mut self.recorder {
            recorder.stop(centers, repair);
        }
        let open_s = self.basis.open_s(station, repair);
        self.stats.stop(centers, repair, open_s);
    }

    /// Returns the carried value of everything in the factory.
    ///
    /// # Errors
    ///
    /// Returns an error if a source has no cost or a sum is too large.
    pub fn assets(&self, world: &World) -> Result<Assets, SimError> {
        let mut assets = Assets::default();
        for book in &self.books {
            assets.stock = add(assets.stock, book.value)?;
        }
        for job in world.jobs().values() {
            assets.wip = add(assets.wip, self.job_cost(job)?.0.total()?)?;
        }
        for transfer in world.transfers().values() {
            assets.transit = add(assets.transit, transfer.value)?;
        }
        for lot in world.processing().values() {
            assets.processing = add(assets.processing, lot.value)?;
        }
        Ok(assets)
    }

    /// Checks that the books agree with the world and that no money is lost.
    ///
    /// The cost grows with the size of the factory. Call it in tests and debug builds.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics at the first difference, because it shows a program error.
    pub fn check(&self, world: &World) -> Result<(), SimError> {
        let mut units = vec![Decimal::ZERO; self.books.len()];
        for (node, balance) in world.stock().iter() {
            let sum = &mut units[self.basis.position(node)?];
            *sum = add(*sum, balance.usable())?;
        }
        let mut held = Holdings::default();
        for (place, (book, units)) in self.books.iter().zip(units).enumerate() {
            let row = &self.basis.places()[place];
            assert_eq!(
                book.units, units,
                "the ledger and the stock of {:?} differ",
                row.node
            );
            assert!(
                book.value >= Decimal::ZERO && (!units.is_zero() || book.value.is_zero()),
                "the value of {:?} is impossible: {book:?}",
                row.node
            );
            held.change(Holding::Stock(row.group), self.at_standard(place, units)?)?;
        }
        for job in world.jobs().values() {
            held.change(Holding::Wip, self.job_cost(job)?.1)?;
        }
        let transit = world.transfers().values().map(|t| (&t.node, t.quantity));
        let processing = world.processing().values().map(|l| (&l.node, l.quantity));
        let away = transit
            .map(|row| (Holding::Transit, row))
            .chain(processing.map(|row| (Holding::Processing, row)));
        for (holding, (node, units)) in away {
            held.change(
                holding,
                self.at_standard(self.basis.position(node)?, units)?,
            )?;
        }
        assert_eq!(
            *self.stats.held(),
            held,
            "the standard values do not match the factory"
        );

        let Totals {
            opening,
            purchased,
            labor,
            overhead,
            shipped,
            losses,
        } = self.totals;
        let Assets {
            stock,
            wip,
            transit,
            processing,
        } = self.assets(world)?;
        let sum = |values: &[Decimal]| values.iter().try_fold(Decimal::ZERO, |a, b| add(a, *b));
        assert_eq!(
            sum(&[opening, purchased, labor, overhead])?,
            sum(&[shipped, losses, stock, wip, transit, processing])?,
            "the ledger lost money: {:?}",
            self.totals
        );
        Ok(())
    }

    /// Closes the books after the last events at the end of the counted days.
    ///
    /// The hours of running operations count until then. Book nothing after this call.
    ///
    /// # Errors
    ///
    /// Returns an error if a source has no cost or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the time is past the end of the counted days.
    pub fn close(&mut self, world: &World) -> Result<(), SimError> {
        self.advance(self.basis.period().end_at())?;
        for job in world.jobs().values() {
            // A released job without a running operation has no hours, so nobody needs its costs.
            for (index, operation) in job.operations.iter().enumerate() {
                if let OperationStatus::Running(run) = &operation.status {
                    let (_, make) = self.basis.make(&job.item_source_id)?;
                    if let Some(rates) = make.operations.get(index) {
                        self.count_work(rates.work_center, run)?;
                    }
                }
            }
        }
        if let Some(vendors) = &mut self.vendors {
            vendors.close(world.purchases().values())?;
        }
        let sales = world.sales().iter().enumerate();
        let open = sales.filter(|(_, sale)| sale.shipped_at.is_none());
        self.open_sales = open.map(|(position, _)| position).collect();
        self.closed = true;
        Ok(())
    }

    /// Ends the extra days before this date. The open lines get no older.
    pub fn end_early(&mut self, date: NaiveDate) {
        self.ended_early_on = Some(date);
    }

    /// Returns the values of the trial.
    ///
    /// Only the sales lines see what the factory did after [Self::close]. This method
    /// closes the books if they are still open.
    ///
    /// # Errors
    ///
    /// Returns an error if the clock does not contain a shipment or if a sum
    /// is too large.
    ///
    /// # Panics
    ///
    /// Panics if open books are past the end of the counted days.
    pub fn finish(mut self, world: &World, clock: &SimClock) -> Result<TrialResult, SimError> {
        if !self.closed {
            self.close(world)?;
        }
        let period = self.basis.period();
        let period = self
            .ended_early_on
            .map_or(period, |date| period.ending(date));
        let Jobs {
            output,
            at_standard,
            losses,
            causes,
        } = self.jobs;
        let mut values = TrialValues {
            output_standard_cost: output,
            job_cost_at_standard: at_standard,
            cause_lot_size: causes.lot_size,
            cause_run_time: causes.run_time,
            cause_material: causes.material,
            cause_scrap: causes.scrap,
            cause_source: causes.source,
            cause_source_received: self.source_received,
            loss_value: losses,
            scrapped_value: Some(self.scrapped_value),
            reduced_orders: Some(self.reduced_orders),
            ..TrialValues::default()
        };
        self.stats.fill(self.basis, &mut values)?;
        let lines =
            stats::count_sales(world.sales(), clock, period, &self.open_sales, &mut values)?;
        let charts = match self.recorder {
            Some(recorder) => {
                let units = |place: usize| self.books[place].units;
                let mut charts =
                    recorder.finish(self.stats.days(), &lines, units, period.end_at())?;
                if let Some(vendors) = self.vendors {
                    charts.vendors = vendors.finish(&charts.item_stock)?;
                }
                charts
            }
            None => TrialCharts::default(),
        };
        Ok(TrialResult {
            values,
            items: self.items,
            charts,
        })
    }
}

/// Books each event of [crate::engine::simulate] with the method of the same name.
///
/// The other events move no value, so they keep the defaults.
impl Observer for Ledger<'_> {
    fn plan_change(
        &mut self,
        date: NaiveDate,
        node: &PoolNodeKey,
        changed: Decimal,
        planned: Decimal,
    ) {
        let Some(rows) = &mut self.plans else { return };
        let period = self.basis.period();
        let Some(place) = self.basis.costed_position(node) else {
            self.plans = None;
            return;
        };
        let day = usize::try_from((date - period.first_date()).num_days())
            .unwrap_or_else(|_| unreachable!("plan dates are in the counted period"));
        let index = place * (rows.len() / self.basis.places().len()) + day;
        for (sum, v) in rows[index].iter_mut().zip([changed, planned]) {
            let Some(next) = sum.checked_add(v) else {
                self.plans = None;
                return;
            };
            *sum = next;
        }
    }

    fn advance(&mut self, now: SchedTime) -> Result<(), SimError> {
        Ledger::advance(self, now)
    }

    fn close(&mut self, world: &World) -> Result<(), SimError> {
        Ledger::close(self, world)
    }

    fn check(&self, world: &World) -> Result<(), SimError> {
        Ledger::check(self, world)
    }

    fn place_purchase(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
        issue_date: NaiveDate,
    ) -> Result<PurchaseId, SimError> {
        Ledger::place_purchase(self, world, lot, issue_date)
    }

    fn receive_purchase(
        &mut self,
        world: &mut World,
        id: PurchaseId,
        usable_at: SchedTime,
    ) -> Result<Purchase, SimError> {
        Ledger::receive_purchase(self, world, id, usable_at)
    }

    fn dispatch(&mut self, world: &mut World, id: TransferId, trip: Trip) -> Result<(), SimError> {
        Ledger::dispatch(self, world, id, trip)
    }

    fn receive_transfer(
        &mut self,
        world: &mut World,
        id: TransferId,
        usable_at: SchedTime,
    ) -> Result<Transfer, SimError> {
        Ledger::receive_transfer(self, world, id, usable_at)
    }

    fn release(&mut self, world: &mut World, supply: SupplyKey) -> Result<ProcessingLot, SimError> {
        Ledger::release(self, world, supply)
    }

    fn take_parts(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
        scope: MaterialScope,
    ) -> Result<Vec<usize>, SimError> {
        Ledger::take_parts(self, world, job, operation, scope)
    }

    fn end_operation(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
    ) -> Result<(), SimError> {
        Ledger::end_operation(self, world, job, operation)
    }

    fn scrapped(&mut self, world: &World, job: JobId, quantity: Decimal) -> Result<(), SimError> {
        Ledger::scrapped(self, world, job, quantity)
    }

    fn reduced(&mut self, _: SupplyKey) {
        Ledger::reduced(self);
    }

    fn finish_job(
        &mut self,
        world: &mut World,
        job: JobId,
        good: Decimal,
        usable_at: SchedTime,
    ) -> Result<Job, SimError> {
        Ledger::finish_job(self, world, job, good, usable_at)
    }

    // The ledger has the time from the last `advance`.
    fn ship(&mut self, world: &mut World, sale: SaleId, _: SchedTime) -> Result<Decimal, SimError> {
        Ledger::ship(self, world, sale)
    }

    fn stop_station(
        &mut self,
        world: &mut World,
        station: &sched_core::ExtKey,
        until: SchedTime,
    ) -> Result<(), SimError> {
        Ledger::stop_station(self, world, station, until);
        Ok(())
    }
}
