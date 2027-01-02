//! The complete state of the factory in one trial.
//!
//! [World] knows stock, orders, jobs, sales and stations. Each method is one
//! event of the factory. It moves the units, keeps the assignments correct
//! and changes nothing else. The main loop decides when an event happens.
//!
//! Every time counts seconds from the start of the run. A method that
//! returns an error can leave the state half changed, so an error ends the
//! trial. A call that does not fit the state is a program error and panics.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{DemandRef, ExtKey, NodeKey, OrderType, PlannedOrderId, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::{BookingPhase, SchedTime, TimeInterval, material::MaterialScope};

use crate::assign::{Assignments, Claim, NewPlan, PlannedLot};
use crate::ids::{JobId, NeedKey, PurchaseId, SaleId, SupplyKey, TransferId, WorkRef};
use crate::stations::WorkHours;
use crate::stock::{Issue, Receipt, Stock, add};
use crate::{SimError, error};

mod short;
pub use short::{LossEffects, LostUnits, PartNeeds};
pub(crate) use short::{job_need, largest_units};

/// Hours that MRP booked for one operation of a lot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookedOperation {
    /// Work center that does the work.
    pub work_center_id: ExtKey,
    /// Seconds of each day. Empty only for a late lot, which books no hours.
    pub days: BTreeMap<NaiveDate, i64>,
}

/// State of the factory before the first plan. The order of the rows has no meaning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opening {
    /// Usable stock. Several rows of one node add up.
    pub stock: Vec<(PoolNodeKey, Decimal)>,
    /// Purchases that have not arrived.
    pub purchases: Vec<OpenPurchase>,
    /// Every sales line and release of the run.
    pub sales: Vec<OpenSale>,
    /// Transfers on their way, with their unique keys. The world gives them their counts.
    pub transfers: Vec<(String, Transfer)>,
    /// Transfers that have not left.
    pub ordered: Vec<(String, OrderedTransfer)>,
    /// Work orders with open units.
    pub jobs: Vec<(String, Job)>,
    /// Every station, by its resource identifier.
    pub stations: Vec<sched_core::ExtKey>,
}

/// A purchase that was placed before the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPurchase {
    /// Unique key in the database, which gives the order of the numbers.
    pub durable_key: String,
    /// Item, site and pool that get the goods.
    pub node: PoolNodeKey,
    /// Units that have not arrived.
    pub quantity: Decimal,
    /// Units that arrived before the start.
    pub received_qty: Decimal,
    /// Date on which the purchase was placed, if known.
    pub issue_date: Option<NaiveDate>,
    /// Promised receipt date.
    pub promised_date: NaiveDate,
    /// Receipt date that the vendor promised, also if it is before the start.
    pub receipt_date: NaiveDate,
    /// Receipt date for which somebody ordered the goods, if it is before the promised one.
    pub wanted_date: Option<NaiveDate>,
    /// Vendor, if known.
    pub vendor_id: Option<ExtKey>,
    /// Active purchase source of this vendor with the first stored priority, if there is one.
    pub item_source_id: Option<ExtKey>,
}

/// A sales line or release to ship.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSale {
    /// Unique key in the database, which gives the order of the sales.
    pub durable_key: String,
    /// The line or release in MRP.
    pub demand: DemandRef,
    /// Sales line that contains this row. All its rows are on time or the line is late.
    pub line: ExtKey,
    /// Item, site and pool that ship.
    pub node: PoolNodeKey,
    /// Date on which the customer needs the units.
    pub need_date: NaiveDate,
    /// Units to ship.
    pub quantity: Decimal,
    /// Units shipped before the start. They still use up the forecast.
    pub fulfilled_qty: Decimal,
    /// Priority in MRP. Lower values come first.
    pub priority: i32,
}

/// A sale in the factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sale {
    /// The row from the start data.
    pub order: OpenSale,
    /// Time of the shipment. The full quantity ships at once.
    pub shipped_at: Option<SchedTime>,
}

/// A real purchase whose goods have not arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Purchase {
    /// Scheduled release before a whole group was issued.
    pub planned_release: Option<NaiveDate>,
    /// Material dates fixed by the plan that created this order.
    pub mrp_dates: Option<mrp_core::MrpDates>,
    /// Place among the real purchases of this item and site, from one.
    pub count: u32,
    /// Item, site and pool that get the goods.
    pub node: Arc<PoolNodeKey>,
    /// Source of the plan. For a purchase from before the start, the source of its vendor.
    pub item_source_id: Option<ExtKey>,
    /// Vendor, if known.
    pub vendor_id: Option<ExtKey>,
    /// Units that have not arrived.
    pub quantity: Decimal,
    /// Units that arrived before the start.
    pub received_qty: Decimal,
    /// Date on which the purchase was placed, if known.
    pub issue_date: Option<NaiveDate>,
    /// Receipt date that the vendor promised first. It never changes, and the values of the
    /// vendor use it.
    pub receipt_date: NaiveDate,
    /// First receipt date of the order, which never changes. A late purchase still covers
    /// the need of this date.
    pub first_date: NaiveDate,
    /// Receipt date that the planner knows.
    pub promised_date: NaiveDate,
    /// Real receipt date. The planner must not see it before the promised date.
    pub arrival_date: NaiveDate,
}

/// A transfer that is ordered but has not left its origin.
///
/// The next plan cannot change it. Its goods at the origin are needs of
/// [Assignments], so a plan can still give it other units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderedTransfer {
    /// Material dates fixed by the plan that created this order.
    pub mrp_dates: Option<mrp_core::MrpDates>,
    /// Place among the real transfers of this item between both sites, from one.
    pub count: u32,
    /// Source of the plan.
    pub item_source_id: ExtKey,
    /// Site that sends the goods.
    pub origin_site_location_id: ExtKey,
    /// Item, site and pool that get the goods.
    pub node: Arc<PoolNodeKey>,
    /// Units to send. Only a loss at the origin makes this number smaller.
    pub quantity: Decimal,
    /// Whether the units fell at least once.
    pub reduced: bool,
    /// Planned departure, which never changes.
    pub release_date: NaiveDate,
    /// Planned receipt before goods processing, which never changes.
    pub receipt_date: NaiveDate,
}

/// A transfer on its way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    /// Scheduled departure and receipt before dispatch.
    pub scheduled: Option<(NaiveDate, NaiveDate)>,
    /// Material dates fixed by the plan that created this order.
    pub mrp_dates: Option<mrp_core::MrpDates>,
    /// Place among the real transfers of this item between both sites, from one.
    pub count: u32,
    /// Source of the plan.
    pub item_source_id: ExtKey,
    /// Site that sent the goods. A phantom left as its parts, which can have several pools.
    pub origin_site_location_id: ExtKey,
    /// Item, site and pool that get the goods.
    pub node: Arc<PoolNodeKey>,
    /// Units on the way.
    pub quantity: Decimal,
    /// Time of the departure.
    pub dispatched_at: SchedTime,
    /// First promised arrival, also if it is before the start. It never changes, and the late
    /// days of the sales use it.
    pub first_promised_at: SchedTime,
    /// Arrival that the planner knows, before goods processing.
    pub promised_arrival_at: SchedTime,
    /// Real arrival, or the end of the clock if it is later. The planner must
    /// not see it before the promised date.
    pub arrival_at: SchedTime,
    /// Value of the goods.
    pub value: Decimal,
}

/// Goods that arrived or were made but are not usable yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessingLot {
    /// Material dates fixed by the plan that created this order.
    pub mrp_dates: Option<mrp_core::MrpDates>,
    /// Item, site and pool that get the goods.
    pub node: Arc<PoolNodeKey>,
    /// Units in the lot.
    pub quantity: Decimal,
    /// First receipt date of the purchase that brought them, if there is one.
    pub first_date: Option<NaiveDate>,
    /// Time at which the goods become usable.
    pub usable_at: SchedTime,
    /// Value of the goods.
    pub value: Decimal,
}

/// A real work order until its last operation ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// Material dates fixed by the plan that created this order.
    pub mrp_dates: Option<mrp_core::MrpDates>,
    /// Place among the real jobs of this item and site, from one.
    pub count: u32,
    /// Item, site and pool that get the good units.
    pub node: Arc<PoolNodeKey>,
    /// Source of the plan.
    pub item_source_id: ExtKey,
    /// BOM revision, which gives the route.
    pub bom_revision_id: ExtKey,
    /// Units to start. This number changes only before the first operation starts.
    ///
    /// It is not the number of units in work. Read that one with [Self::units].
    pub start_qty: Decimal,
    /// Units that the plan wanted to start, which never change.
    pub planned_start_qty: Decimal,
    /// Good units that the job is expected to make.
    ///
    /// The latest forecast is capped at the unreceived order quantity.
    pub quantity: Decimal,
    /// Actual postings including work before the trial.
    pub facts: mrp_core::open_job::Facts,
    /// Count an order only once in the loss statistics.
    pub(crate) loss_counted: bool,
    /// Planned release date, which never changes.
    pub release_date: NaiveDate,
    /// Planned receipt date, which never changes.
    pub receipt_date: NaiveDate,
    /// Receipt date for which somebody wanted the units, if it is before the planned one. Only
    /// an order from before the start has it.
    pub wanted_date: Option<NaiveDate>,
    /// Whether somebody worked on the order or took parts for it before the start of the run.
    pub started_before: bool,
    /// Hours that MRP booked for each operation, which never change. A late lot has no
    /// days. Absent if MRP planned the lot without hours.
    pub booked: Option<Vec<BookedOperation>>,
    /// Due time in the scheduler, which never changes.
    pub due_at: SchedTime,
    /// Operations in route order.
    pub operations: Vec<JobOperation>,
    /// Parts in the order of the plan that made the job.
    pub lines: Vec<JobLine>,
}

impl Job {
    /// Returns the units that are scrapped until now.
    pub fn scrapped(&self) -> Decimal {
        self.operations.iter().map(|row| row.scrapped).sum()
    }

    /// Returns the units in work: the units to start without the scrapped ones.
    pub fn units(&self) -> Decimal {
        // Nobody can scrap more units than the job has.
        mrp_core::qty::in_work(self.start_qty, self.scrapped())
    }

    /// Order total and remaining claims including postings before the trial.
    fn after_loss(&self) -> (Decimal, Decimal) {
        let scrap = self.facts.steps.iter().map(|s| s.scrap).sum();
        mrp_core::qty::after_loss(
            self.facts.promised,
            self.facts.started,
            scrap,
            self.facts.built,
        )
    }

    /// Order header after posting actual scrap, before forecasting later losses.
    #[cfg(feature = "test-util")]
    pub fn order_quantity(&self) -> Decimal {
        self.after_loss().0
    }

    /// Current forecast of work at an operation.
    ///
    /// # Panics
    ///
    /// The factory must have copied the route at release and the index must be on it.
    pub fn step(&self, index: usize) -> mrp_core::open_job::Step {
        found(self.operations[index].work, "forecast for operation", index)
    }

    fn set_work(&mut self, work: mrp_core::open_job::Work) {
        self.quantity = work.good;
        for (operation, step) in self.operations.iter_mut().zip(work.steps) {
            operation.work = Some(step);
        }
    }

    /// Returns the position of the first operation that has not started.
    pub fn first_waiting(&self) -> Option<usize> {
        let mut rows = self.operations.iter();
        rows.position(|row| row.status == OperationStatus::Waiting)
    }

    /// Returns the units that an operation works on, without the scrap of the operations before it.
    pub fn units_at(&self, operation: usize) -> Decimal {
        let before = self.operations.iter().take(operation);
        mrp_core::qty::in_work(
            self.start_qty,
            before.map(|row| row.scrapped).sum::<Decimal>(),
        )
    }
}

/// One operation of a job.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobOperation {
    /// Forecast after the latest posting.
    pub work: Option<mrp_core::open_job::Step>,
    /// Original local date of a slot imported at the start of the trial.
    pub published_start: Option<NaiveDate>,
    /// Start in the current schedule. Absent if the schedule has no place for it.
    pub scheduled_start_at: Option<SchedTime>,
    /// End in the current schedule. A running operation keeps the end known at the last schedule.
    pub scheduled_end_at: Option<SchedTime>,
    /// Seconds of the current schedule by date. Empty if MRP uses the booked days.
    pub scheduled: BTreeMap<NaiveDate, i64>,
    /// Progress in the factory.
    pub status: OperationStatus,
    /// Units that this operation lost.
    pub scrapped: Decimal,
    /// Units of the job that need no work of this operation, because it finished or skipped
    /// them before the start of the run.
    pub done_qty: Decimal,
    /// Seconds of setup and run that it worked before the start, at the rates of the route.
    pub before_s: (u64, u64),
}

impl JobOperation {
    /// Whether these units of the job pass the operation without work.
    ///
    /// They finished it before the start, or somebody bypassed it.
    pub(crate) fn is_passed(&self) -> bool {
        let worked = match &self.status {
            OperationStatus::Waiting => false,
            OperationStatus::Running(run) | OperationStatus::Done(run) => {
                run.setup_s > 0 || run.run_s > 0
            }
        };
        !worked && !self.done_qty.is_zero() && self.work.is_some_and(|s| s.open.is_zero())
    }
}

/// Progress of an operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OperationStatus {
    /// Not started.
    #[default]
    Waiting,
    /// On a station until the end of its work.
    Running(
        /// Station, times and work.
        OperationRun,
    ),
    /// Finished.
    Done(
        /// Station, times and work.
        OperationRun,
    ),
}

/// Real work of one operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRun {
    /// Station, absent for an operation without work.
    pub station: Option<sched_core::ExtKey>,
    /// Start of the setup.
    pub start_at: SchedTime,
    /// End of the run.
    pub end_at: SchedTime,
    /// Seconds of setup.
    pub setup_s: u64,
    /// Seconds of run.
    pub run_s: u64,
    /// Seconds of run without a random run time, for the units that the operation works on.
    pub standard_run_s: u64,
    /// Working time by phase, without breaks and stops.
    pub segments: Vec<WorkSegment>,
}

/// Working time without a break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkSegment {
    /// Setup or run.
    pub phase: BookingPhase,
    /// Start and end.
    pub interval: TimeInterval,
}

/// One part of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobLine {
    /// Original operation, starts and line of a stored job, including previous issues.
    pub stored: Option<(usize, Decimal, mrp_core::open_job::Part)>,
    /// Component factors at release.
    pub factors: Option<crate::engine::PartUse>,
    /// Item, site and pool of the part.
    pub node: Arc<PoolNodeKey>,
    /// Position of the operation that uses the part.
    pub operation: usize,
    /// Saved order line key or BOM line keys from the job to the part.
    pub path: Vec<Arc<str>>,
    /// Date on which MRP needed the part when it planned the job, which never changes.
    pub need_date: NaiveDate,
    /// Units including component loss for all units that the plan wanted to start.
    pub planned: Decimal,
    /// Units issued during the trial, including parts taken in advance.
    pub issued: Decimal,
    /// Units of the next or most recent issue.
    pub needed: Decimal,
    /// Units that the job took before the start of the run. They are not in `needed`.
    pub before: Decimal,
    /// Units of the job when it took the part. Zero before.
    pub units: Decimal,
    /// Whether the job has its parts or needs none.
    pub taken: bool,
    /// Value of the parts when the job took them.
    pub value: Decimal,
}

/// A place where one operation runs at a time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Station {
    /// Operation on the station.
    pub running: Option<(JobId, usize)>,
    /// End of a repair, if the station is stopped.
    pub down_until: Option<SchedTime>,
    /// Whether the last operation since the plan ended before its scheduled end.
    pub ended_early: bool,
    /// Scheduled operations that have not started, by scheduled start.
    pub queue: VecDeque<QueuedOperation>,
}

/// A scheduled operation that has not started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedOperation {
    /// Job or planned lot.
    pub work: WorkRef,
    /// Position in the route.
    pub operation: usize,
    /// Scheduled start.
    pub start_at: SchedTime,
    /// Scheduled end.
    pub end_at: SchedTime,
}

// Real orders only. The common number keeps the keys in order of creation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Counters {
    order: u64,
    purchases: BTreeMap<NodeKey, u32>,
    jobs: BTreeMap<NodeKey, u32>,
    transfers: BTreeMap<(NodeKey, ExtKey), u32>,
}

impl Counters {
    fn next(&mut self) -> u64 {
        self.order += 1;
        self.order
    }
}

fn count<K: Ord>(counts: &mut BTreeMap<K, u32>, key: K) -> u32 {
    let count = counts.entry(key).or_default();
    *count += 1;
    *count
}

fn item_site(node: &PoolNodeKey) -> NodeKey {
    NodeKey {
        item_id: node.item_id.clone(),
        site_location_id: node.site_location_id.clone(),
    }
}

/// Stock, orders, jobs, sales and stations of one trial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct World {
    stock: Stock,
    assignments: Assignments,
    lots: BTreeMap<PlannedOrderId, PlannedLot>,
    purchases: BTreeMap<PurchaseId, Purchase>,
    ordered: BTreeMap<TransferId, OrderedTransfer>,
    transfers: BTreeMap<TransferId, Transfer>,
    jobs: BTreeMap<JobId, Job>,
    processing: BTreeMap<SupplyKey, ProcessingLot>,
    sales: Vec<Sale>,
    sale_ids: BTreeMap<DemandRef, SaleId>,
    stations: BTreeMap<sched_core::ExtKey, Station>,
    // The scheduler gives an operation without work no station.
    without_station: VecDeque<QueuedOperation>,
    // Reservations survive completion, but never cancellation. Only planned
    // work dates use these hours when building the next snapshot.
    pub(crate) finished_bookings: Vec<BookedOperation>,
    // Scheduled seconds of planned lots. A lot that becomes a job takes them with it.
    lot_hours: BTreeMap<(PlannedOrderId, usize), BTreeMap<NaiveDate, i64>>,
    // Units that needs miss because of a loss. Only the rules of short production read them,
    // and no plan does. An entry of a need that is not open any more has no meaning.
    lost: BTreeMap<NeedKey, Vec<LostUnits>>,
    counters: Counters,
}

impl World {
    pub(crate) fn expire_bookings(&mut self, today: NaiveDate) {
        self.finished_bookings.retain_mut(|op| {
            while op
                .days
                .first_key_value()
                .is_some_and(|(date, _)| *date < today)
            {
                op.days.pop_first();
            }
            !op.days.is_empty()
        });
    }

    /// Models manual orders without a source plan or a published schedule.
    ///
    /// # Errors
    ///
    /// Returns a quantity error if the manual route cannot be forecast.
    #[cfg(feature = "test-util")]
    pub fn manual_orders(&mut self) -> Result<(), SimError> {
        self.set_queues(BTreeMap::new(), Vec::new());
        for job in self.jobs.values_mut() {
            job.mrp_dates = None;
            for (post, op) in job.facts.steps.iter_mut().zip(&job.operations) {
                if matches!(op.status, OperationStatus::Done(_)) {
                    post.finished = true;
                }
            }
            job.set_work(job.facts.forecast()?);
            for op in &mut job.operations {
                op.published_start = None;
                op.scheduled_start_at = None;
                op.scheduled_end_at = None;
            }
        }
        for transfer in self.transfers.values_mut() {
            transfer.mrp_dates = None;
            transfer.scheduled = None;
        }
        Ok(())
    }

    /// Builds the factory at the start of a trial.
    ///
    /// # Errors
    ///
    /// Returns invalid start data for a negative quantity, a duplicate key or
    /// an open order without units.
    pub fn new(opening: Opening) -> Result<Self, SimError> {
        let Opening {
            stock: mut rows,
            mut purchases,
            mut sales,
            transfers,
            ordered,
            jobs,
            stations,
        } = opening;
        let mut stock = Stock::default();
        rows.sort_unstable();
        for (node, quantity) in rows {
            if quantity < Decimal::ZERO {
                return Err(error::invalid_start(format!(
                    "{node:?} has {quantity} units"
                )));
            }
            stock.open(&Arc::new(node), quantity)?;
        }

        let mut counters = Counters::default();
        purchases.sort_unstable_by(|a, b| a.durable_key.cmp(&b.durable_key));
        unique(purchases.iter().map(|p| p.durable_key.as_str()))?;
        let mut open = BTreeMap::new();
        for row in purchases {
            if row.quantity <= Decimal::ZERO {
                return Err(error::invalid_start(format!(
                    "purchase {} has no open units",
                    row.durable_key
                )));
            }
            let id = PurchaseId(counters.next());
            open.insert(
                id,
                Purchase {
                    mrp_dates: None,
                    count: count(&mut counters.purchases, item_site(&row.node)),
                    node: Arc::new(row.node),
                    item_source_id: row.item_source_id,
                    vendor_id: row.vendor_id,
                    quantity: row.quantity,
                    received_qty: row.received_qty,
                    planned_release: None,
                    issue_date: row.issue_date,
                    receipt_date: row.receipt_date,
                    first_date: row.wanted_date.unwrap_or(row.promised_date),
                    promised_date: row.promised_date,
                    arrival_date: row.promised_date,
                },
            );
        }

        let mut moving = BTreeMap::new();
        for mut row in by_key(transfers)? {
            let lane = (item_site(&row.node), row.origin_site_location_id.clone());
            row.count = count(&mut counters.transfers, lane);
            moving.insert(TransferId(counters.next()), row);
        }
        let mut waiting = BTreeMap::new();
        for mut row in by_key(ordered)? {
            let lane = (item_site(&row.node), row.origin_site_location_id.clone());
            row.count = count(&mut counters.transfers, lane);
            waiting.insert(TransferId(counters.next()), row);
        }
        let mut work = BTreeMap::new();
        for mut row in by_key(jobs)? {
            row.count = count(&mut counters.jobs, item_site(&row.node));
            work.insert(JobId(counters.next()), row);
        }

        sales.sort_unstable_by(|a, b| a.durable_key.cmp(&b.durable_key));
        unique(sales.iter().map(|s| s.durable_key.as_str()))?;
        let mut sale_ids = BTreeMap::new();
        for (index, row) in sales.iter().enumerate() {
            if row.quantity <= Decimal::ZERO {
                return Err(error::invalid_start(format!(
                    "sale {} has no open units",
                    row.durable_key
                )));
            }
            if sale_ids.insert(row.demand.clone(), SaleId(index)).is_some() {
                return Err(error::invalid_start(format!(
                    "sale {} appears twice",
                    row.durable_key
                )));
            }
        }
        Ok(Self {
            stock,
            assignments: Assignments::default(),
            lots: BTreeMap::new(),
            purchases: open,
            ordered: waiting,
            transfers: moving,
            jobs: work,
            processing: BTreeMap::new(),
            sales: sales
                .into_iter()
                .map(|order| Sale {
                    order,
                    shipped_at: None,
                })
                .collect(),
            sale_ids,
            stations: stations
                .into_iter()
                .map(|id| (id, Station::default()))
                .collect(),
            without_station: VecDeque::new(),
            finished_bookings: Vec::new(),
            lot_hours: BTreeMap::new(),
            lost: BTreeMap::new(),
            counters,
        })
    }

    /// Returns the quantities in stock.
    pub fn stock(&self) -> &Stock {
        &self.stock
    }

    /// Returns the open needs and their units.
    pub fn assignments(&self) -> &Assignments {
        &self.assignments
    }

    /// Returns the orders of the current plan that are not real yet.
    pub fn lots(&self) -> &BTreeMap<PlannedOrderId, PlannedLot> {
        &self.lots
    }

    /// Returns the purchases whose goods have not arrived.
    pub fn purchases(&self) -> &BTreeMap<PurchaseId, Purchase> {
        &self.purchases
    }

    /// Returns the ordered transfers that have not left.
    pub fn ordered(&self) -> &BTreeMap<TransferId, OrderedTransfer> {
        &self.ordered
    }

    /// Returns the transfers on their way.
    pub fn transfers(&self) -> &BTreeMap<TransferId, Transfer> {
        &self.transfers
    }

    /// Returns the unfinished jobs.
    pub(crate) fn copy_yields(
        &mut self,
        id: JobId,
        planner: &impl crate::engine::Planner,
        whole: &std::collections::BTreeSet<ExtKey>,
    ) -> Result<(), SimError> {
        let Some(job) = self.jobs.get_mut(&id) else {
            unreachable!("new job")
        };
        job.facts.whole = whole.contains(&job.node.item_id);
        for (i, step) in job.facts.steps.iter_mut().enumerate() {
            step.yield_pct = planner.operation_yield(&job.item_source_id, i);
        }
        job.set_work(job.facts.forecast()?);
        let mut changed = Vec::new();
        for (index, line) in job.lines.iter_mut().enumerate() {
            let part = planner.part_use(&job.item_source_id, &line.path)?;
            line.factors = Some(part);
            let input = found(
                job.operations[line.operation].work,
                "operation",
                line.operation,
            )
            .units;
            let need = part.need(input, whole.contains(&line.node.item_id))?;
            if need != line.needed {
                changed.push((index, need));
            }
        }
        for (index, need) in changed {
            self.set_needed(id, index, need)?;
        }
        Ok(())
    }

    /// Jobs currently in the factory.
    pub fn jobs(&self) -> &BTreeMap<JobId, Job> {
        &self.jobs
    }

    /// Returns the received goods that are not usable yet, by the order that brought them.
    pub fn processing(&self) -> &BTreeMap<SupplyKey, ProcessingLot> {
        &self.processing
    }

    /// Returns every sale by [SaleId], shipped or not.
    pub fn sales(&self) -> &[Sale] {
        &self.sales
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn add_sale(&mut self, order: OpenSale) {
        self.sale_ids
            .insert(order.demand.clone(), SaleId(self.sales.len()));
        self.sales.push(Sale {
            order,
            shipped_at: None,
        });
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn cancel_sale(&mut self, due: NaiveDate) {
        let index = self.sales.iter().position(|s| s.order.need_date == due);
        self.sales.remove(found(index, "sale due on", due));
        self.sale_ids = self
            .sales
            .iter()
            .enumerate()
            .map(|(i, s)| (s.order.demand.clone(), SaleId(i)))
            .collect();
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn shift_schedule(&mut self, id: JobId, days: i64) {
        let job = found(self.jobs.get_mut(&id), "job", id);
        for op in &mut job.operations {
            for at in [&mut op.scheduled_start_at, &mut op.scheduled_end_at]
                .into_iter()
                .flatten()
            {
                at.0 += days * 86400;
            }
            op.scheduled = std::mem::take(&mut op.scheduled)
                .into_iter()
                .map(|(d, s)| (d + chrono::TimeDelta::days(days), s))
                .collect();
        }
    }

    /// Finds the sale behind an MRP demand.
    pub fn sale_id(&self, demand: &DemandRef) -> Option<SaleId> {
        self.sale_ids.get(demand).copied()
    }

    /// Returns every station by its resource identifier.
    pub fn stations(&self) -> &BTreeMap<sched_core::ExtKey, Station> {
        &self.stations
    }

    /// Returns the scheduled operations that need no station, by scheduled start.
    pub fn without_station(&self) -> &VecDeque<QueuedOperation> {
        &self.without_station
    }

    /// Replaces the planned orders and every assignment by a new plan.
    ///
    /// Units in stock, real orders and taken parts stay. The queues of the
    /// stations are empty until [Self::set_queues].
    ///
    /// # Errors
    ///
    /// Returns an invalid plan if it names something that the factory does not
    /// have, or if it gives away more units than there are.
    pub fn apply_plan(&mut self, plan: NewPlan) -> Result<(), SimError> {
        let NewPlan {
            links,
            mut lots,
            mut needs,
            pegs,
        } = plan;
        lots.sort_unstable_by_key(|lot| lot.id);
        if let Some([lot, _]) = lots.array_windows().find(|[a, b]| a.id == b.id) {
            return Err(error::invalid_plan(format!("{:?} appears twice", lot.id)));
        }
        for lot in &mut lots {
            lot.lines.sort_unstable_by_key(|line| line.requirement);
        }
        self.lots = lots.into_iter().map(|lot| (lot.id, lot)).collect();

        needs.sort_unstable_by_key(|row| row.key);
        if let Some([row, _]) = needs.array_windows().find(|[a, b]| a.key == b.key) {
            return Err(error::invalid_plan(format!(
                "{:?} has more than one requirement",
                row.key
            )));
        }
        for row in &needs {
            if row.quantity <= Decimal::ZERO || !self.wants(row.key, &row.node, row.quantity) {
                return Err(error::invalid_plan(format!(
                    "{:?} does not need {} units of {:?}",
                    row.key, row.quantity, row.node
                )));
            }
        }
        // Every need of a lot belongs to a line, so equal numbers mean that no line is missing.
        let parts = needs
            .iter()
            .filter(|row| matches!(row.key, NeedKey::PlannedLine(..)))
            .count();
        if parts != self.lots.values().map(|lot| lot.lines.len()).sum::<usize>() {
            return Err(error::invalid_plan(
                "a part of a planned lot has no requirement",
            ));
        }
        self.lost = self.share_losses(&needs, &pegs)?;
        self.assignments = Assignments::rebuild(&mut self.stock, needs, pegs, links)?;
        for (supply, claims) in self.assignments.coming() {
            let (units, claimed) = self.claimed(supply, claims)?;
            if claimed > units {
                return Err(error::invalid_plan(format!(
                    "{supply:?} brings {units} units, but the plan uses {claimed}"
                )));
            }
        }
        self.set_queues(BTreeMap::new(), Vec::new());
        self.set_hours(WorkHours::new());
        Ok(())
    }

    // Whether a need is open for exactly this quantity of this node.
    fn wants(&self, key: NeedKey, node: &PoolNodeKey, quantity: Decimal) -> bool {
        match key {
            NeedKey::PlannedLine(lot, requirement) => self
                .lots
                .get(&lot)
                .and_then(|lot| lot.line(requirement))
                .is_some_and(|line| *line.node == *node && line.quantity == quantity),
            NeedKey::JobLine(job, line) => self
                .jobs
                .get(&job)
                .and_then(|job| job.lines.get(line))
                .is_some_and(|line| !line.taken && *line.node == *node && line.needed == quantity),
            // Only the plan knows the parts of a phantom, here and in a sale.
            NeedKey::PlannedTransfer(lot, _) => self.lots.get(&lot).is_some_and(|lot| {
                lot.order_type == OrderType::Transfer
                    && (lot.node.item_id != node.item_id || lot.quantity == quantity)
            }),
            NeedKey::Transfer(id, _) => self.ordered.get(&id).is_some_and(|row| {
                row.origin_site_location_id == node.site_location_id
                    && (row.node.item_id != node.item_id || row.quantity == quantity)
            }),
            NeedKey::Sale(sale, _) => self.sales.get(sale.0).is_some_and(|sale| {
                sale.shipped_at.is_none()
                    && (sale.order.node != *node || sale.order.quantity == quantity)
            }),
            NeedKey::Other(_) => true,
        }
    }

    // Units that an order brings and units that its claims expect.
    fn claimed(&self, supply: SupplyKey, claims: &[Claim]) -> Result<(Decimal, Decimal), SimError> {
        let (node, units) = self
            .arrival(supply)
            .ok_or_else(|| error::invalid_plan(format!("{supply:?} is not on its way")))?;
        let mut claimed = Decimal::ZERO;
        for claim in claims {
            let need = found(self.assignments.need(claim.need), "need", claim.need).node();
            if *need != **node {
                return Err(error::invalid_plan(format!(
                    "{supply:?} brings {node:?}, but {:?} needs {need:?}",
                    claim.need
                )));
            }
            claimed = add(claimed, claim.quantity)?;
        }
        Ok((units, claimed))
    }

    // Node and units of an order that has not reached the usable stock.
    fn arrival(&self, supply: SupplyKey) -> Option<(&Arc<PoolNodeKey>, Decimal)> {
        if let Some(lot) = self.processing.get(&supply) {
            return Some((&lot.node, lot.quantity));
        }
        match supply {
            SupplyKey::Planned(id) => self.lots.get(&id).map(|row| (&row.node, row.quantity)),
            SupplyKey::Purchase(id) => self.purchases.get(&id).map(|row| (&row.node, row.quantity)),
            SupplyKey::Job(id) => self.jobs.get(&id).map(|row| (&row.node, row.quantity)),
            SupplyKey::Transfer(id) => {
                let ordered = self.ordered.get(&id).map(|row| (&row.node, row.quantity));
                let moving = self.transfers.get(&id);
                ordered.or_else(|| moving.map(|row| (&row.node, row.quantity)))
            }
        }
    }

    /// Replaces the queues of the stations by a new schedule.
    ///
    /// Give each list by scheduled start, then by the sort key of the
    /// operation. An operation without work goes into the second list. The
    /// schedule also gives the waiting operations of each job their times.
    ///
    /// # Panics
    ///
    /// Panics if a list is not in order or names an unknown station.
    pub fn set_queues(
        &mut self,
        queues: BTreeMap<sched_core::ExtKey, Vec<QueuedOperation>>,
        without_station: Vec<QueuedOperation>,
    ) {
        for operation in self.jobs.values_mut().flat_map(|job| &mut job.operations) {
            match &operation.status {
                OperationStatus::Waiting => {
                    operation.published_start = None;
                    operation.scheduled_start_at = None;
                    operation.scheduled_end_at = None;
                }
                // The scheduler sees the station closed until this end.
                OperationStatus::Running(run) => operation.scheduled_end_at = Some(run.end_at),
                OperationStatus::Done(_) => {}
            }
        }
        for station in self.stations.values_mut() {
            station.ended_early = false;
            station.queue.clear();
        }
        for (id, queue) in queues {
            self.plan_times(&queue);
            found(self.stations.get_mut(&id), "station", &id).queue = queue.into();
        }
        self.plan_times(&without_station);
        self.without_station = without_station.into();
    }

    fn plan_times(&mut self, queue: &[QueuedOperation]) {
        assert!(
            queue.is_sorted_by_key(|entry| entry.start_at),
            "a queue must be in order of the scheduled start"
        );
        for entry in queue {
            if let WorkRef::Job(id) = entry.work {
                let job = found(self.jobs.get_mut(&id), "job", id);
                let operation = found(job.operations.get_mut(entry.operation), "operation", entry);
                operation.scheduled_start_at = Some(entry.start_at);
                operation.scheduled_end_at = Some(entry.end_at);
            }
        }
    }

    /// Replaces the scheduled seconds of all work.
    ///
    /// # Panics
    ///
    /// Panics if a job or an operation does not exist.
    pub fn set_hours(&mut self, hours: WorkHours) {
        for operation in self.jobs.values_mut().flat_map(|job| &mut job.operations) {
            // The scheduler blocks the station for running work and gives
            // it no new slot. Keep its original hours for elapsed time.
            if !matches!(operation.status, OperationStatus::Running(_)) {
                operation.scheduled.clear();
            }
        }
        self.lot_hours.clear();
        for ((work, operation), days) in hours {
            match work {
                WorkRef::Job(id) => {
                    let job = found(self.jobs.get_mut(&id), "job", id);
                    found(job.operations.get_mut(operation), "operation", operation).scheduled =
                        days;
                }
                WorkRef::Planned(id) => {
                    self.lot_hours.insert((id, operation), days);
                }
            }
        }
    }

    /// Returns the parts that an operation takes when it starts.
    ///
    /// With order scope the first operation takes the parts of the whole job.
    ///
    /// # Panics
    ///
    /// Panics if the work does not exist.
    pub fn parts(
        &self,
        work: WorkRef,
        operation: usize,
        scope: MaterialScope,
    ) -> Vec<(NeedKey, Decimal)> {
        let all = scope == MaterialScope::Order && operation == 0;
        match work {
            WorkRef::Job(id) => found(self.jobs.get(&id), "job", id)
                .lines
                .iter()
                .enumerate()
                .filter(|(_, line)| !line.taken && (all || line.operation == operation))
                .map(|(index, line)| (NeedKey::JobLine(id, index), line.needed))
                .collect(),
            WorkRef::Planned(id) => found(self.lots.get(&id), "planned lot", id)
                .lines
                .iter()
                .filter(|line| all || line.operation == operation)
                .map(|line| (NeedKey::PlannedLine(id, line.requirement), line.quantity))
                .collect(),
        }
    }

    /// Whether every part of an operation is in stock, reserved for it or free.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the work does not exist.
    pub fn has_parts(
        &self,
        work: WorkRef,
        operation: usize,
        scope: MaterialScope,
    ) -> Result<bool, SimError> {
        self.assignments
            .can_take(&self.stock, &self.parts(work, operation, scope))
    }

    /// Places a planned purchase on this date. The goods arrive on the promised date.
    ///
    /// The promised date is the planned receipt, also if the purchase goes out before its
    /// release date together with its group.
    ///
    /// # Panics
    ///
    /// Panics if the current plan has no such purchase.
    pub fn place_purchase(&mut self, lot: PlannedOrderId, issue_date: NaiveDate) -> PurchaseId {
        let id = PurchaseId(self.counters.next());
        let row = self.take_lot(lot, OrderType::Purchase);
        self.assignments
            .rename_supply(SupplyKey::Planned(lot), SupplyKey::Purchase(id));
        self.purchases.insert(
            id,
            Purchase {
                mrp_dates: Some(row.mrp_dates),
                count: count(&mut self.counters.purchases, item_site(&row.node)),
                node: row.node,
                item_source_id: Some(row.item_source_id),
                vendor_id: row.vendor_id,
                quantity: row.quantity,
                received_qty: Decimal::ZERO,
                planned_release: Some(row.release_date),
                issue_date: Some(issue_date),
                receipt_date: row.receipt_date,
                first_date: row.receipt_date,
                promised_date: row.receipt_date,
                arrival_date: row.receipt_date,
            },
        );
        id
    }

    fn take_lot(&mut self, id: PlannedOrderId, order_type: OrderType) -> PlannedLot {
        let lot = found(self.lots.remove(&id), "planned lot", id);
        assert_eq!(lot.order_type, order_type, "{id:?} has another type");
        lot
    }

    /// Changes the promised and the real receipt date of a purchase.
    ///
    /// # Panics
    ///
    /// Panics if the purchase does not exist or has arrived.
    pub fn set_purchase_dates(
        &mut self,
        id: PurchaseId,
        promised_date: NaiveDate,
        arrival_date: NaiveDate,
    ) {
        let purchase = found(self.purchases.get_mut(&id), "purchase", id);
        purchase.promised_date = promised_date;
        purchase.arrival_date = arrival_date;
    }

    /// Receives a purchase. Its goods go into processing with this value.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the purchase does not exist or has arrived.
    pub fn receive_purchase(
        &mut self,
        id: PurchaseId,
        usable_at: SchedTime,
        value: Decimal,
    ) -> Result<Purchase, SimError> {
        let purchase = found(self.purchases.remove(&id), "purchase", id);
        let lot = ProcessingLot {
            mrp_dates: purchase.mrp_dates,
            node: purchase.node.clone(),
            quantity: purchase.quantity,
            first_date: Some(purchase.first_date),
            usable_at,
            value,
        };
        self.process(SupplyKey::Purchase(id), Receipt::Purchase, lot)?;
        Ok(purchase)
    }

    fn process(
        &mut self,
        supply: SupplyKey,
        receipt: Receipt,
        lot: ProcessingLot,
    ) -> Result<(), SimError> {
        self.stock.receive(&lot.node, receipt, lot.quantity)?;
        let previous = self.processing.insert(supply, lot);
        assert!(previous.is_none(), "{supply:?} arrived twice");
        Ok(())
    }

    /// Makes goods in processing usable and gives them to the needs of their order.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the order has no goods in processing.
    pub fn release(&mut self, supply: SupplyKey) -> Result<ProcessingLot, SimError> {
        let lot = found(
            self.processing.remove(&supply),
            "goods in processing of",
            supply,
        );
        self.stock.release(&lot.node, lot.quantity)?;
        self.assignments
            .arrive(&mut self.stock, supply, &lot.node, lot.quantity)?;
        Ok(lot)
    }

    /// Whether a planned transfer can become real.
    ///
    /// A transfer without a need could never leave, because nobody knows its parts. It
    /// stays in the plan.
    pub fn can_order(&self, lot: PlannedOrderId) -> bool {
        !self.assignments.of_planned_transfer(lot).is_empty()
    }

    /// Orders a planned transfer. It takes no goods until it leaves.
    ///
    /// The transfer keeps the claims of the lot, also those at the origin.
    ///
    /// # Panics
    ///
    /// Panics if [Self::can_order] is false.
    pub fn order_transfer(&mut self, lot: PlannedOrderId) -> TransferId {
        let id = TransferId(self.counters.next());
        let row = self.take_lot(lot, OrderType::Transfer);
        let mut origin = None;
        for (index, (key, _)) in (0..).zip(self.assignments.of_planned_transfer(lot)) {
            let node = found(self.assignments.need(key), "need", key).node();
            // MRP plans all parts at the source site of the transfer.
            origin.get_or_insert_with(|| node.site_location_id.clone());
            self.rename_need(key, NeedKey::Transfer(id, index));
        }
        let origin = found(origin, "origin of", lot);
        self.assignments
            .rename_supply(SupplyKey::Planned(lot), SupplyKey::Transfer(id));
        let lane = (item_site(&row.node), origin.clone());
        self.ordered.insert(
            id,
            OrderedTransfer {
                mrp_dates: Some(row.mrp_dates),
                count: count(&mut self.counters.transfers, lane),
                item_source_id: row.item_source_id,
                origin_site_location_id: origin,
                node: row.node,
                quantity: row.quantity,
                reduced: false,
                release_date: row.release_date,
                receipt_date: row.receipt_date,
            },
        );
        id
    }

    /// Whether all goods of an ordered transfer are at the origin, reserved for it or free.
    ///
    /// An item that is a phantom at the origin leaves as its parts.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the transfer does not exist or has left.
    pub fn can_dispatch(&self, id: TransferId) -> Result<bool, SimError> {
        found(self.ordered.get(&id), "ordered transfer", id);
        let needs = self.assignments.of_transfer(id);
        Ok(!needs.is_empty() && self.assignments.can_take(&self.stock, &needs)?)
    }

    /// Sends an ordered transfer, which then arrives at the promised time.
    ///
    /// The function gives the value of units that leave a node.
    ///
    /// # Errors
    ///
    /// Returns an error if the function fails or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if [Self::can_dispatch] is false.
    pub fn dispatch(
        &mut self,
        id: TransferId,
        trip: sched_core::Trip,
        mut value: impl FnMut(&PoolNodeKey, Decimal) -> Result<Decimal, SimError>,
    ) -> Result<(), SimError> {
        assert!(self.can_dispatch(id)?, "the goods of {id:?} are not there");
        let row = found(self.ordered.remove(&id), "ordered transfer", id);
        let mut total = Decimal::ZERO;
        for (key, quantity) in self.assignments.of_transfer(id) {
            let node = found(self.assignments.need(key), "need", key).shared_node();
            total = add(total, value(&node, quantity)?)?;
            self.assignments
                .take(&mut self.stock, key, Issue::Send, quantity)?;
        }
        self.transfers.insert(
            id,
            Transfer {
                scheduled: row.mrp_dates.map(|_| (row.release_date, row.receipt_date)),
                mrp_dates: row.mrp_dates,
                count: row.count,
                item_source_id: row.item_source_id,
                origin_site_location_id: row.origin_site_location_id,
                node: row.node,
                quantity: row.quantity,
                dispatched_at: trip.dispatch_at,
                first_promised_at: trip.arrival_at,
                promised_arrival_at: trip.arrival_at,
                arrival_at: trip.arrival_at,
                value: total,
            },
        );
        Ok(())
    }

    /// Changes the promised and the real arrival of a transfer.
    ///
    /// # Panics
    ///
    /// Panics if the transfer does not exist or has arrived.
    pub fn set_transfer_times(
        &mut self,
        id: TransferId,
        promised_arrival_at: SchedTime,
        arrival_at: SchedTime,
    ) {
        let transfer = found(self.transfers.get_mut(&id), "transfer", id);
        transfer.promised_arrival_at = promised_arrival_at;
        transfer.arrival_at = arrival_at;
    }

    /// Receives a transfer. Its goods go into processing with their value.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the transfer does not exist or has arrived.
    pub fn receive_transfer(
        &mut self,
        id: TransferId,
        usable_at: SchedTime,
    ) -> Result<Transfer, SimError> {
        let transfer = found(self.transfers.remove(&id), "transfer", id);
        let lot = ProcessingLot {
            mrp_dates: transfer.mrp_dates,
            node: transfer.node.clone(),
            quantity: transfer.quantity,
            first_date: None,
            usable_at,
            value: transfer.value,
        };
        self.process(SupplyKey::Transfer(id), Receipt::Transfer, lot)?;
        Ok(transfer)
    }

    /// Turns a planned lot into a job. It takes no parts and starts no operation.
    ///
    /// The job keeps the units, claims and queue places of the lot.
    ///
    /// # Panics
    ///
    /// Panics if the current plan has no such work order.
    pub fn create_job(&mut self, lot: PlannedOrderId) -> JobId {
        let id = JobId(self.counters.next());
        let row = self.take_lot(lot, OrderType::Work);
        self.assignments
            .rename_supply(SupplyKey::Planned(lot), SupplyKey::Job(id));
        let mut lines = Vec::with_capacity(row.lines.len());
        for (index, line) in row.lines.into_iter().enumerate() {
            self.rename_need(
                NeedKey::PlannedLine(lot, line.requirement),
                NeedKey::JobLine(id, index),
            );
            lines.push(JobLine {
                stored: None,
                factors: None,
                node: line.node,
                operation: line.operation,
                path: line.path,
                need_date: line.need_date,
                planned: line.quantity,
                issued: Decimal::ZERO,
                needed: line.quantity,
                before: Decimal::ZERO,
                units: Decimal::ZERO,
                taken: false,
                value: Decimal::ZERO,
            });
        }
        let mut operations = vec![JobOperation::default(); row.operations];
        for (index, operation) in operations.iter_mut().enumerate() {
            operation.scheduled = self.lot_hours.remove(&(lot, index)).unwrap_or_default();
        }
        let queues = self.stations.values_mut().map(|station| &mut station.queue);
        for entry in queues.chain([&mut self.without_station]).flatten() {
            if entry.work == WorkRef::Planned(lot) {
                entry.work = WorkRef::Job(id);
                let operation = found(operations.get_mut(entry.operation), "operation", *entry);
                operation.scheduled_start_at = Some(entry.start_at);
                operation.scheduled_end_at = Some(entry.end_at);
            }
        }
        self.jobs.insert(
            id,
            Job {
                mrp_dates: Some(row.mrp_dates),
                count: count(&mut self.counters.jobs, item_site(&row.node)),
                node: row.node,
                item_source_id: row.item_source_id,
                bom_revision_id: found(row.bom_revision_id, "BOM revision of", lot),
                start_qty: row.start_qty,
                planned_start_qty: row.start_qty,
                quantity: row.quantity,
                loss_counted: false,
                facts: mrp_core::open_job::Facts {
                    started: row.start_qty,
                    promised: row.quantity,
                    built: Decimal::ZERO,
                    rate: Decimal::ONE,
                    whole: false,
                    steps: vec![
                        mrp_core::open_job::Posting {
                            yield_pct: Decimal::ONE_HUNDRED,
                            completed: Decimal::ZERO,
                            scrap: Decimal::ZERO,
                            finished: false,
                            target: None,
                        };
                        row.operations
                    ],
                },
                release_date: row.release_date,
                receipt_date: row.receipt_date,
                wanted_date: None,
                started_before: false,
                booked: row.booked,
                due_at: found(row.due_at, "due time of", lot),
                operations,
                lines,
            },
        );
        id
    }

    /// Sets the real need of one part before the job takes it.
    ///
    /// If the job needs less than planned, the other reserved units become free.
    /// A line without a need counts as taken, with a value of zero.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the line does not exist, if it is taken or if the number is negative.
    pub fn set_needed(
        &mut self,
        id: JobId,
        line: usize,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let job = found(self.jobs.get_mut(&id), "job", id);
        let row = found(job.lines.get_mut(line), "part of the job at", line);
        assert!(!row.taken, "{id:?} has its part {line} already");
        assert!(
            quantity >= Decimal::ZERO,
            "{id:?} cannot need {quantity} units"
        );
        row.needed = quantity;
        row.taken = quantity.is_zero();
        self.assignments
            .resize(&mut self.stock, NeedKey::JobLine(id, line), quantity)
    }

    /// Takes every part of an operation out of the stock and returns their lines.
    ///
    /// The function gives the value of units that leave a node.
    ///
    /// # Errors
    ///
    /// Returns an error if the function fails or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if [Self::has_parts] is false.
    pub fn take_parts(
        &mut self,
        id: JobId,
        operation: usize,
        scope: MaterialScope,
        mut value: impl FnMut(&PoolNodeKey, Decimal) -> Result<Decimal, SimError>,
    ) -> Result<Vec<usize>, SimError> {
        let parts = self.parts(WorkRef::Job(id), operation, scope);
        assert!(
            self.assignments.can_take(&self.stock, &parts)?,
            "the parts of {id:?} are not there"
        );
        let job = found(self.jobs.get_mut(&id), "job", id);
        let units = job.units();
        let mut taken = Vec::with_capacity(parts.len());
        for (key, quantity) in parts {
            let NeedKey::JobLine(_, index) = key else {
                continue;
            };
            let line = &mut job.lines[index];
            line.value = add(line.value, value(&line.node, quantity)?)?;
            line.issued = add(line.issued, quantity)?;
            line.taken = true;
            line.units = units;
            self.assignments
                .take(&mut self.stock, key, Issue::Use, quantity)?;
            taken.push(index);
        }
        Ok(taken)
    }

    /// Starts the next operation of a job, on its station if it has work.
    ///
    /// # Panics
    ///
    /// Panics if the operation is not in a queue, if an earlier operation is
    /// open, if a part is missing or if the station is not idle.
    pub fn start_operation(&mut self, id: JobId, operation: usize, run: OperationRun) {
        let place = |entry: &QueuedOperation| {
            entry.work == WorkRef::Job(id) && entry.operation == operation
        };
        let queues = self.stations.values_mut().map(|station| &mut station.queue);
        let queue = queues
            .chain([&mut self.without_station])
            .find(|queue| queue.iter().any(place));
        found(queue, "queue with operation", (id, operation)).retain(|entry| !place(entry));

        let job = found(self.jobs.get_mut(&id), "job", id);
        let done = |row: &JobOperation| matches!(row.status, OperationStatus::Done(_));
        assert!(
            job.operations[..operation].iter().all(done)
                && job.operations[operation].status == OperationStatus::Waiting,
            "operation {operation} of {id:?} is not the next one"
        );
        assert!(
            job.lines
                .iter()
                .all(|line| line.taken || line.operation != operation),
            "operation {operation} of {id:?} starts without a part"
        );
        if let Some(key) = &run.station {
            let station = found(self.stations.get_mut(key), "station", key);
            assert!(
                station.running.is_none() && station.down_until.is_none(),
                "station {key:?} is not idle"
            );
            station.running = Some((id, operation));
        }
        job.operations[operation].status = OperationStatus::Running(run);
    }

    /// Ends a running operation and frees its station.
    ///
    /// # Panics
    ///
    /// Panics if the operation is not running.
    pub fn end_operation(&mut self, id: JobId, operation: usize) {
        let job = found(self.jobs.get_mut(&id), "job", id);
        let row = found(job.operations.get_mut(operation), "operation", operation);
        let run = match std::mem::take(&mut row.status) {
            OperationStatus::Running(run) => Some(run),
            _ => None,
        };
        let run = found(run, "running operation", (id, operation));
        if let Some(key) = &run.station {
            let station = found(self.stations.get_mut(key), "station", key);
            station.running = None;
            station.ended_early = row.scheduled_end_at.is_some_and(|end| run.end_at < end);
        }
        row.status = OperationStatus::Done(run);
    }

    /// Replaces the work of a running operation, for example after a stop.
    ///
    /// # Panics
    ///
    /// Panics if the operation is not running or if the station changes.
    pub fn change_run(&mut self, id: JobId, operation: usize, run: OperationRun) {
        let job = found(self.jobs.get_mut(&id), "job", id);
        let row = found(job.operations.get_mut(operation), "operation", operation);
        assert!(
            matches!(&row.status, OperationStatus::Running(old) if old.station == run.station),
            "operation {operation} of {id:?} does not run on {:?}",
            run.station
        );
        row.status = OperationStatus::Running(run);
    }

    /// Sets the end of a repair, or opens the station again with `None`.
    ///
    /// A running operation stays on the station.
    ///
    /// # Panics
    ///
    /// Panics if the station does not exist.
    pub fn set_down(&mut self, station: &sched_core::ExtKey, until: Option<SchedTime>) {
        found(self.stations.get_mut(station), "station", station).down_until = until;
    }

    /// Closes a job after its last operation. Its good units go into processing.
    ///
    /// A job without units closes at once, and its other operations never run.
    ///
    /// Without good units nothing arrives, and the needs of the job lose their
    /// claims. The caller books the cost of the returned job.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if an operation of a job with units or a part is open, or if the good units
    /// are negative.
    pub fn finish_job(
        &mut self,
        id: JobId,
        good: Decimal,
        usable_at: SchedTime,
        value: Decimal,
    ) -> Result<Job, SimError> {
        let job = found(self.jobs.remove(&id), "job", id);
        let empty = job.units().is_zero();
        let closed = |row: &JobOperation| match row.status {
            OperationStatus::Done(_) => true,
            OperationStatus::Waiting => empty,
            OperationStatus::Running(_) => false,
        };
        assert!(
            job.lines.iter().all(|line| line.taken) && job.operations.iter().all(closed),
            "{id:?} is not finished"
        );
        self.leave_queues(id, &job);
        assert!(good >= Decimal::ZERO, "{id:?} cannot make {good} units");
        let supply = SupplyKey::Job(id);
        if good.is_zero() {
            self.assignments
                .arrive(&mut self.stock, supply, &job.node, good)?;
        } else {
            let lot = ProcessingLot {
                mrp_dates: job.mrp_dates,
                node: job.node.clone(),
                quantity: good,
                first_date: job.wanted_date,
                usable_at,
                value,
            };
            self.process(supply, Receipt::Job, lot)?;
        }
        Ok(job)
    }

    /// Whether the full quantity of a sale is in stock, reserved for it or free.
    ///
    /// A sale that is not in the current plan cannot ship, because nobody
    /// knows its parts.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    pub fn can_ship(&self, sale: SaleId) -> Result<bool, SimError> {
        let needs = self.assignments.of_sale(sale);
        Ok(!needs.is_empty() && self.assignments.can_take(&self.stock, &needs)?)
    }

    /// Ships the full quantity of a sale and returns its value.
    ///
    /// The function gives the value of units that leave a node.
    ///
    /// # Errors
    ///
    /// Returns an error if the function fails or a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if [Self::can_ship] is false.
    pub fn ship(
        &mut self,
        sale: SaleId,
        at: SchedTime,
        mut value: impl FnMut(&PoolNodeKey, Decimal) -> Result<Decimal, SimError>,
    ) -> Result<Decimal, SimError> {
        assert!(self.can_ship(sale)?, "the units of {sale:?} are not there");
        let mut total = Decimal::ZERO;
        for (key, quantity) in self.assignments.of_sale(sale) {
            let node = found(self.assignments.need(key), "need", key).shared_node();
            total = add(total, value(&node, quantity)?)?;
            self.assignments
                .take(&mut self.stock, key, Issue::Ship, quantity)?;
        }
        found(self.sales.get_mut(sale.0), "sale", sale).shipped_at = Some(at);
        Ok(total)
    }

    /// Checks that all parts of the state agree with each other.
    ///
    /// The cost grows with the size of the state. Call it in tests and debug builds.
    ///
    /// # Panics
    ///
    /// Panics at the first difference, because it shows a program error.
    pub fn check(&self) {
        self.stock.check();
        self.assignments.check(&self.stock);
        for (key, need) in self.assignments.needs() {
            assert!(
                self.wants(key, need.node(), need.open()),
                "{key:?} does not need what its need says: {need:?}"
            );
        }
        for (supply, claims) in self.assignments.coming() {
            // A plan assigns the forecast, including receipt rounding.
            // Until the next plan, real units can still cover a larger claim.
            let result = self.claimed(supply, claims).map(|(forecast, claimed)| {
                let available = match supply {
                    SupplyKey::Job(id) if claimed > forecast => self
                        .jobs
                        .get(&id)
                        .map_or(forecast, |job| job.after_loss().1.max(forecast)),
                    _ => forecast,
                };
                (available, claimed)
            });
            // A finished job can have fewer good units than its needs expect.
            let short =
                matches!(supply, SupplyKey::Job(_)) && self.processing.contains_key(&supply);
            assert!(
                matches!(result, Ok((units, claimed)) if short || claimed <= units),
                "the claims on {supply:?} do not fit: {result:?}"
            );
        }
        let mut processing = BTreeMap::<&PoolNodeKey, Decimal>::new();
        for lot in self.processing.values() {
            *processing.entry(&lot.node).or_default() += lot.quantity;
        }
        for (node, balance) in self.stock.iter() {
            assert_eq!(
                processing.get(node).copied().unwrap_or_default(),
                balance.processing(),
                "the lots in processing of {node:?} do not match its stock"
            );
        }
        for (key, rows) in &self.lost {
            assert!(
                !rows.is_empty() && rows.iter().all(|row| row.units > Decimal::ZERO),
                "the lost units of {key:?} are impossible: {rows:?}"
            );
        }
        for (key, station) in &self.stations {
            if let Some((id, operation)) = station.running {
                let row = &found(self.jobs.get(&id), "job", id).operations[operation];
                assert!(
                    matches!(&row.status, OperationStatus::Running(run) if run.station.as_ref() == Some(key)),
                    "station {key:?} and {id:?} disagree"
                );
            }
        }
    }
}

// The order of the keys gives the numbers, so the order of the rows has no meaning.
fn by_key<T>(mut rows: Vec<(String, T)>) -> Result<impl Iterator<Item = T>, SimError> {
    rows.sort_by(|(a, _), (b, _)| a.cmp(b));
    unique(rows.iter().map(|(key, _)| key.as_str()))?;
    Ok(rows.into_iter().map(|(_, row)| row))
}

fn unique<'a>(keys: impl Iterator<Item = &'a str>) -> Result<(), SimError> {
    let mut last = None;
    for key in keys {
        if last == Some(key) {
            return Err(error::invalid_start(format!("{key} appears twice")));
        }
        last = Some(key);
    }
    Ok(())
}

#[expect(clippy::panic, reason = "a wrong key is a program error")]
#[track_caller]
fn found<T>(record: Option<T>, name: &str, key: impl fmt::Debug) -> T {
    record.unwrap_or_else(|| panic!("the factory has no {name} {key:?}"))
}
