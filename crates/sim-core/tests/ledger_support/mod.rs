//! A small catalog with costs, and a factory that runs one order at a time.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::collections::BTreeMap;

use cost_core::{CostInput, Rate, RawOperation, StandardCosts, standard_costs};
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{ExtKey, ItemSource, OrderType, PlanningSnapshot, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{BookingPhase, SchedTime, TimeInterval, Trip};
use sim_core::SimError;
use sim_core::assign::NewPlan;
use sim_core::basis::{CostBasis, Period, StationCalendar};
use sim_core::calendar::SimClock;
use sim_core::charts::{ChartInput, ChartPlan, SalesLineOwner};
use sim_core::fixture::{clock, date, lot, need, part, settings};
use sim_core::ids::{JobId, NeedKey, SaleId, SupplyKey, TransferId, WorkRef};
use sim_core::input::Case;
use sim_core::ledger::{Ledger, TrialResult};
use sim_core::world::{
    OpenPurchase, OpenSale, Opening, OperationRun, QueuedOperation, WorkSegment, World,
};

pub const HOUR: i64 = 3600;

pub fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

pub fn key(text: &str) -> ExtKey {
    ExtKey(text.into())
}

pub fn station(name: &str) -> sched_core::ExtKey {
    sched_core::ExtKey(name.into())
}

pub fn span(from: i64, to: i64) -> TimeInterval {
    TimeInterval {
        start_at: SchedTime(from),
        end_at: SchedTime(to),
    }
}

/// Compares two numbers with a tolerance of 1e-12 of the larger one.
#[track_caller]
pub fn assert_near(actual: Decimal, expected: Decimal, name: &str) {
    let limit = actual.abs().max(expected.abs()).max(Decimal::ONE) * d("0.000000000001");
    assert!(
        (actual - expected).abs() <= limit,
        "{name}: {actual} is not {expected}"
    );
}

/// Compares a number with a text of six decimal places.
#[track_caller]
pub fn assert_six(actual: Decimal, expected: &str, name: &str) {
    assert_eq!(
        sim_core::result::round_stored(actual),
        d(expected),
        "{name}"
    );
}

type Change = Box<dyn Fn(&mut ItemSource)>;

/// Items, sources and cost inputs, with one work center and its station for each name.
pub struct Catalog {
    pub plan: SnapshotBuilder,
    pub input: CostInput,
    pub site: ExtKey,
    changes: Vec<(ExtKey, Change)>,
    allowances: Vec<(ExtKey, Decimal)>,
    pub stations: Vec<StationCalendar>,
    /// Last day of the cost interval, which starts on day 0.
    pub last_day: i32,
}

impl Catalog {
    pub fn new() -> Self {
        Self {
            plan: SnapshotBuilder::default(),
            input: CostInput::default(),
            site: key("site"),
            changes: Vec::new(),
            allowances: Vec::new(),
            stations: Vec::new(),
            last_day: 0,
        }
    }

    pub fn price(&mut self, item: &PoolNodeKey, cost: &str) {
        self.input.unit_costs.insert(item.item_id.clone(), d(cost));
    }

    pub fn bought(&mut self, name: &str, cost: &str) -> PoolNodeKey {
        let item = self.plan.item(name);
        self.plan.buy(&item, 1);
        self.price(&item, cost);
        item
    }

    /// Adds a work center with one station of the same name.
    pub fn center(&mut self, name: &str, labor: &str, overhead: &str, open: Vec<TimeInterval>) {
        let rate = Rate {
            labor: Some(d(labor)),
            overhead: Some(d(overhead)),
        };
        self.input.rates.insert(key(name), rate);
        self.stations.push(StationCalendar {
            station: station(name),
            work_center_id: key(name),
            open,
        });
    }

    /// Adds a make source with a BOM of (part, units, allowance) and operations of
    /// (work center, setup hours, units for each hour).
    pub fn made(
        &mut self,
        item: &PoolNodeKey,
        parts: &[(&PoolNodeKey, &str, &str)],
        operations: &[(&str, &str, &str)],
        standard_lot: &str,
        yield_pct: &'static str,
        priority: u32,
    ) -> ExtKey {
        let revision = self.plan.bom(item);
        for (part, quantity, allowance) in parts {
            let line = self.plan.component(&revision, part, d(quantity));
            self.allowances.push((line, d(allowance)));
        }
        let rows = operations
            .iter()
            .zip(1..)
            .map(|((center, setup, rate), n)| {
                let number = format!("{}-{n}", revision.0);
                RawOperation {
                    id: key(&number),
                    number,
                    work_center_id: key(center),
                    setup_s: Some(d(setup) * d("3600")),
                    run_rate: Some(d(rate)),
                }
            });
        self.input
            .operations
            .insert(revision.clone(), rows.collect());
        let source = self.plan.make(item, &revision, 1);
        self.input
            .standard_lots
            .insert(source.clone(), d(standard_lot));
        self.change(&source, move |s| {
            s.yield_pct = d(yield_pct);
            s.priority = priority;
        });
        source
    }

    pub fn change(&mut self, source: &ExtKey, change: impl Fn(&mut ItemSource) + 'static) {
        self.changes.push((source.clone(), Box::new(change)));
    }

    pub fn finish(
        self,
    ) -> (
        PlanningSnapshot,
        StandardCosts,
        CostInput,
        Vec<StationCalendar>,
    ) {
        let mut snapshot = self.plan.build();
        snapshot.calc_horizon_date = day(self.last_day);
        for (id, change) in &self.changes {
            let source = snapshot.sources.iter_mut().find(|s| s.id == *id);
            change(source.unwrap());
        }
        for (id, allowance) in &self.allowances {
            let mut lines = snapshot.boms.iter_mut().flat_map(|bom| &mut bom.components);
            let line = lines.find(|line| line.bom_operation_line_id == *id);
            line.unwrap().scrap_allowance_rate = *allowance;
        }
        let costs = standard_costs(&snapshot, &self.input).unwrap();
        (snapshot, costs, self.input, self.stations)
    }

    /// Prepares the costs for a run of some days with an uncounted part before them.
    pub fn basis(self, warm_up_days: u32, days: u32) -> (CostBasis, SimClock) {
        let clock = clock(warm_up_days + days + 1, &[]);
        (self.basis_with(&clock, warm_up_days, days), clock)
    }

    /// Prepares the costs for a run with another clock.
    pub fn basis_with(self, clock: &SimClock, warm_up_days: u32, days: u32) -> CostBasis {
        let (snapshot, costs, input, stations) = self.finish();
        let mut settings = settings(days, &["base"]);
        settings.warm_up_days = warm_up_days;
        let period = Period::new(clock, &settings).unwrap();
        CostBasis::new(&snapshot, &input.unit_costs, &costs, &stations, period).unwrap()
    }
}

/// Plans the charts of one policy with one trial.
pub fn chart_plan(
    basis: &CostBasis,
    clock: &SimClock,
    sales: &[OpenSale],
    stock_items: &[&PoolNodeKey],
) -> ChartPlan {
    let owners = sales.iter().map(|sale| {
        let owner = SalesLineOwner {
            sales_order_id: key("order"),
            customer_id: key("customer"),
            numbers: None,
        };
        (sale.line.clone(), owner)
    });
    ChartPlan::new(&ChartInput {
        clock,
        basis,
        trials: 1,
        cases: vec![(Case::default(), sales)],
        owners: &owners.collect(),
        stock_items: stock_items
            .iter()
            .map(|node| node.item_id.clone())
            .collect(),
    })
    .unwrap()
}

/// The work of one job.
pub struct Work<'a> {
    pub item: &'a PoolNodeKey,
    pub source: &'a ExtKey,
    pub started: &'a str,
    /// Item, units planned and units used by the first operation.
    pub parts: &'a [(&'a PoolNodeKey, &'a str, &'a str)],
    /// Station, seconds of setup and seconds of run.
    pub operations: &'a [(&'a str, u64, u64)],
}

/// A world with its ledger. Every step checks both.
pub struct Factory<'a> {
    pub world: World,
    pub ledger: Ledger<'a>,
    pub now: i64,
}

impl<'a> Factory<'a> {
    pub fn new(
        basis: &'a CostBasis,
        stock: &[(&PoolNodeKey, &str)],
        purchases: Vec<OpenPurchase>,
        sales: Vec<OpenSale>,
        stations: &[&str],
    ) -> Self {
        Self::with_charts(basis, None, stock, purchases, sales, stations)
    }

    /// Records the charts if there is a plan.
    pub fn with_charts(
        basis: &'a CostBasis,
        charts: Option<&'a ChartPlan>,
        stock: &[(&PoolNodeKey, &str)],
        purchases: Vec<OpenPurchase>,
        sales: Vec<OpenSale>,
        stations: &[&str],
    ) -> Self {
        let stock = stock.iter().map(|(node, n)| ((*node).clone(), d(n)));
        let world = World::new(Opening {
            stock: stock.collect(),
            purchases,
            sales,
            stations: stations.iter().map(|name| station(name)).collect(),
        })
        .unwrap();
        let ledger = match charts {
            Some(charts) => Ledger::recording(basis, &world, charts),
            None => Ledger::new(basis, &world),
        };
        let ledger = ledger.unwrap();
        Self {
            world,
            ledger,
            now: 0,
        }
    }

    pub fn check(&self) {
        self.world.check();
        self.ledger.check(&self.world).unwrap();
    }

    pub fn at(&mut self, now: i64) {
        self.now = now;
        self.ledger.advance(SchedTime(now)).unwrap();
    }

    fn plan(&mut self, plan: NewPlan) {
        self.world.apply_plan(plan).unwrap();
    }

    /// Creates a job, takes its parts and starts nothing.
    pub fn open_job(&mut self, work: &Work<'_>, good: &str) -> JobId {
        let mut row = lot(1, OrderType::Work, work.item, d(good));
        row.start_qty = d(work.started);
        row.item_source_id = work.source.clone();
        row.operations = work.operations.len();
        let mut plan = NewPlan::default();
        for (rank, (node, planned, _)) in (1..).zip(work.parts) {
            plan.needs.push(part(&mut row, rank, 0, node, d(planned)));
        }
        let id = row.id;
        plan.lots.push(row);
        self.plan(plan);
        let mut queues = BTreeMap::<_, Vec<_>>::new();
        for (operation, (name, ..)) in work.operations.iter().enumerate() {
            queues
                .entry(station(name))
                .or_default()
                .push(QueuedOperation {
                    work: WorkRef::Planned(id),
                    operation,
                    start_at: SchedTime(self.now),
                    end_at: SchedTime(self.now),
                });
        }
        self.world.set_queues(queues, Vec::new());
        let job = self.world.create_job(id);
        for (line, (_, planned, used)) in work.parts.iter().enumerate() {
            if planned != used {
                self.world.set_needed(job, line, d(used)).unwrap();
            }
        }
        let scope = MaterialScope::Operation;
        self.ledger
            .take_parts(&mut self.world, job, 0, scope)
            .unwrap();
        self.check();
        job
    }

    /// Starts an operation now, without a break, and returns its end.
    pub fn start(
        &mut self,
        job: JobId,
        operation: usize,
        (name, setup_s, run_s): (&str, u64, u64),
    ) -> i64 {
        let start_at = SchedTime(self.now);
        let middle = start_at.0.checked_add_unsigned(setup_s).unwrap();
        let end = middle.checked_add_unsigned(run_s).unwrap();
        let phases = [
            (BookingPhase::Setup, span(start_at.0, middle)),
            (BookingPhase::Run, span(middle, end)),
        ];
        let segments = phases.map(|(phase, interval)| WorkSegment { phase, interval });
        let run = OperationRun {
            station: Some(station(name)),
            start_at,
            end_at: SchedTime(end),
            setup_s,
            run_s,
            segments: segments.to_vec(),
        };
        self.world.start_operation(job, operation, run);
        end
    }

    pub fn end(&mut self, job: JobId, operation: usize) {
        self.ledger
            .end_operation(&mut self.world, job, operation)
            .unwrap();
        self.check();
    }

    /// Closes the job now. The good units are usable at once.
    pub fn close(&mut self, job: JobId, good: &str) {
        self.finish_job(job, good).unwrap();
        if d(good) > Decimal::ZERO {
            self.release(SupplyKey::Job(job));
        }
        self.check();
    }

    pub fn finish_job(&mut self, job: JobId, good: &str) -> Result<(), SimError> {
        let now = SchedTime(self.now);
        self.ledger
            .finish_job(&mut self.world, job, d(good), now)
            .map(|_| ())
    }

    pub fn release(&mut self, supply: SupplyKey) {
        self.ledger.release(&mut self.world, supply).unwrap();
        self.check();
    }

    /// Runs a complete job from now until its last operation ends.
    pub fn make(&mut self, work: &Work<'_>, good: &str) {
        let planned = if d(good).is_zero() { "1" } else { good };
        let job = self.open_job(work, planned);
        for (index, operation) in work.operations.iter().enumerate() {
            let end = self.start(job, index, *operation);
            self.at(end);
            self.end(job, index);
        }
        self.close(job, good);
    }

    /// Places a purchase and receives it at once. The goods stay in processing.
    pub fn buy(&mut self, item: &PoolNodeKey, source: &ExtKey, quantity: &str) -> SupplyKey {
        let mut row = lot(1, OrderType::Purchase, item, d(quantity));
        row.item_source_id = source.clone();
        let id = row.id;
        self.plan(NewPlan {
            lots: vec![row],
            ..NewPlan::default()
        });
        let id = self.world.place_purchase(id, date(0));
        let now = SchedTime(self.now);
        self.ledger
            .receive_purchase(&mut self.world, id, now)
            .unwrap();
        self.check();
        SupplyKey::Purchase(id)
    }

    /// Sends a transfer now.
    pub fn send(
        &mut self,
        from: &PoolNodeKey,
        to: &PoolNodeKey,
        source: &ExtKey,
        quantity: &str,
    ) -> TransferId {
        let mut row = lot(1, OrderType::Transfer, to, d(quantity));
        row.item_source_id = source.clone();
        let id = row.id;
        self.plan(NewPlan {
            needs: vec![need(NeedKey::PlannedTransfer(id, 0), 1, from, d(quantity))],
            lots: vec![row],
            ..NewPlan::default()
        });
        let trip = Trip {
            dispatch_at: SchedTime(self.now),
            arrival_at: SchedTime(self.now + HOUR),
        };
        let id = self.world.order_transfer(id);
        self.ledger.dispatch(&mut self.world, id, trip).unwrap();
        self.check();
        id
    }

    /// Receives a transfer now. The goods stay in processing.
    pub fn arrive(&mut self, id: TransferId) {
        let now = SchedTime(self.now);
        self.ledger
            .receive_transfer(&mut self.world, id, now)
            .unwrap();
        self.check();
    }

    /// Ships a sale now and returns its value.
    pub fn ship(&mut self, sale: usize) -> Decimal {
        let row = &self.world.sales()[sale].order;
        let row = need(NeedKey::Sale(SaleId(sale), 0), 1, &row.node, row.quantity);
        self.plan(NewPlan {
            needs: vec![row],
            ..NewPlan::default()
        });
        let value = self.ledger.ship(&mut self.world, SaleId(sale)).unwrap();
        self.check();
        value
    }

    pub fn finish(self, clock: &SimClock) -> TrialResult {
        self.ledger.finish(&self.world, clock).unwrap()
    }
}
