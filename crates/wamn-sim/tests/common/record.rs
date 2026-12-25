//! Records what the simulation of a plant does, in the order in which it happens.
//!
//! `sim_core::fixture::follow` keeps the plans of the same run. A test repeats the events on a
//! database.
#![expect(clippy::expect_used, reason = "a failed step stops the test")]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{ExtKey, PlannedOrderId};
use rust_decimal::Decimal;
use sched_core::{SchedTime, SchedulingResult, SchedulingSnapshot, Trip};
use sim_core::SimError;
use sim_core::assign::NewPlan;
use sim_core::engine::{NoObserver, Observer, PartUse, Planner, RandomEvents, TrialPlan, simulate};
use sim_core::fixture::plant::PlantInputs;
use sim_core::ids::{JobId, PurchaseId, SaleId, TransferId, WorkRef};
use sim_core::planner::{PlanWatch, PolicyPlanner, Stage};
use sim_core::release::ReleaseRule;
use sim_core::stations::Schedule;
use sim_core::world::{OperationRun, OperationStatus, Purchase, Transfer, World};

/// Seconds of one finished operation by date, with its work center.
pub type BookedDays = (ExtKey, BTreeMap<NaiveDate, i64>);

/// One operation in a schedule: work, line number, start and end.
pub type Placed = (WorkRef, i32, Option<SchedTime>, Option<SchedTime>);

/// One event of the factory.
#[derive(Debug, Clone)]
pub enum Event {
    /// A plan at midnight.
    Plan {
        /// Date of the plan.
        date: NaiveDate,
        /// Days that MRP booked for operations that are finished. The database keeps only
        /// the days of open work.
        finished: Vec<BookedDays>,
    },
    /// The schedule after a plan.
    Schedule(Vec<Placed>),
    /// A planned work order became a job.
    Released(PlannedOrderId, JobId),
    /// A planned purchase went to the vendor.
    Placed(PlannedOrderId, PurchaseId),
    /// The goods of a purchase arrived.
    Received(PurchaseId),
    /// A planned transfer was ordered.
    Ordered(PlannedOrderId, TransferId),
    /// The goods of a transfer left their site.
    Dispatched(TransferId),
    /// The goods of a transfer arrived.
    Arrived(TransferId),
    /// An operation took its parts and started. The number is its position in the route.
    Started(JobId, usize, SchedTime),
    /// An operation ended.
    Ended(JobId, usize, SchedTime),
    /// An operation lost units. The event comes before the end of the operation.
    Scrapped(Loss),
    /// A sales line was shipped, by its identifier.
    Shipped(ExtKey),
}

/// Units that an operation lost, and the job after the loss.
#[derive(Debug, Clone)]
pub struct Loss {
    /// The job.
    pub job: JobId,
    /// Position of the operation in the route.
    pub step: usize,
    /// End of the operation.
    pub at: SchedTime,
    /// Lost units.
    pub units: Decimal,
    /// Good units that the job still promises.
    pub quantity: Decimal,
    /// Units in work.
    pub left: Decimal,
    /// Open needs of the parts, in the order of the route.
    pub needs: Vec<Decimal>,
}

struct Log {
    events: RefCell<Vec<Event>>,
    now: Cell<SchedTime>,
    schedule: RefCell<Option<SchedulingSnapshot>>,
}

impl Log {
    fn add(&self, event: Event) {
        self.events.borrow_mut().push(event);
    }

    fn placed(&self, result: &SchedulingResult) {
        let input = self.schedule.borrow_mut().take();
        let input = input.expect("the input comes before the schedule");
        let orders = input.orders.iter();
        let lines: BTreeMap<_, _> = orders
            .flat_map(|order| {
                let steps = order.operations.iter();
                steps.map(|step| {
                    let key = (order.order_ref.clone(), step.op_id.clone());
                    (key, step.line_number)
                })
            })
            .collect();
        let rows = result.operations.iter().map(|row| {
            let key = &row.op_key;
            let work = WorkRef::from_order_ref(&key.order_ref).expect("work of the simulation");
            let line = lines[&(key.order_ref.clone(), key.op_id.clone())];
            (work, line, row.scheduled_start_at, row.scheduled_end_at)
        });
        let rows = rows.collect();
        self.add(Event::Schedule(rows));
    }
}

impl PlanWatch for &Log {
    fn stage(&self, _: NaiveDate, stage: Stage<'_>) {
        match stage {
            Stage::Schedule(input) => *self.schedule.borrow_mut() = Some(input.clone()),
            Stage::Factory(result) => self.placed(result),
            Stage::MrpInput | Stage::Mrp(_) | Stage::Plan(_) | Stage::ScheduleInput => {}
        }
    }
}

struct Office<'a> {
    planner: PolicyPlanner<'a, &'a Log>,
    log: &'a Log,
}

impl Planner for Office<'_> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<NewPlan, SimError> {
        let closed = world.history().hours().values().flatten();
        let jobs = world.jobs().values().flat_map(|job| {
            let booked = job.booked.iter().flatten();
            let steps = booked.zip(&job.operations);
            steps.filter(|(_, step)| matches!(step.status, OperationStatus::Done(_)))
        });
        let finished = closed.chain(jobs.map(|(booked, _)| booked));
        let finished = finished.map(|row| (row.work_center_id.clone(), row.days.clone()));
        self.log.add(Event::Plan {
            date,
            finished: finished.collect(),
        });
        self.planner.plan(date, now, world)
    }

    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError> {
        self.planner.schedule(date, now, world)
    }

    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.planner.part_use(source, path)
    }
}

struct Floor<'a>(&'a Log);

impl Observer for Floor<'_> {
    fn advance(&mut self, now: SchedTime) -> Result<(), SimError> {
        self.0.now.set(now);
        Ok(())
    }

    fn place_purchase(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
        issue_date: NaiveDate,
    ) -> Result<PurchaseId, SimError> {
        let id = NoObserver.place_purchase(world, lot, issue_date)?;
        self.0.add(Event::Placed(lot, id));
        Ok(id)
    }

    fn receive_purchase(
        &mut self,
        world: &mut World,
        id: PurchaseId,
        usable_at: SchedTime,
    ) -> Result<Purchase, SimError> {
        self.0.add(Event::Received(id));
        NoObserver.receive_purchase(world, id, usable_at)
    }

    fn order_transfer(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
    ) -> Result<TransferId, SimError> {
        let id = NoObserver.order_transfer(world, lot)?;
        self.0.add(Event::Ordered(lot, id));
        Ok(id)
    }

    fn dispatch(&mut self, world: &mut World, id: TransferId, trip: Trip) -> Result<(), SimError> {
        self.0.add(Event::Dispatched(id));
        NoObserver.dispatch(world, id, trip)
    }

    fn receive_transfer(
        &mut self,
        world: &mut World,
        id: TransferId,
        usable_at: SchedTime,
    ) -> Result<Transfer, SimError> {
        self.0.add(Event::Arrived(id));
        NoObserver.receive_transfer(world, id, usable_at)
    }

    fn create_job(&mut self, world: &mut World, lot: PlannedOrderId) -> Result<JobId, SimError> {
        let id = NoObserver.create_job(world, lot)?;
        self.0.add(Event::Released(lot, id));
        Ok(id)
    }

    fn start_operation(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
        run: OperationRun,
    ) -> Result<(), SimError> {
        self.0.add(Event::Started(job, operation, self.0.now.get()));
        NoObserver.start_operation(world, job, operation, run)
    }

    fn end_operation(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
    ) -> Result<(), SimError> {
        self.0.add(Event::Ended(job, operation, self.0.now.get()));
        NoObserver.end_operation(world, job, operation)
    }

    fn scrapped(&mut self, world: &World, job: JobId, units: Decimal) -> Result<(), SimError> {
        // A person posts the loss first and then reports the end of the operation.
        let ended = self.0.events.borrow_mut().pop();
        let Some(Event::Ended(id, step, at)) = ended else {
            unreachable!("a job loses units at the end of an operation, not after {ended:?}")
        };
        assert_eq!(id, job);
        let row = &world.jobs()[&job];
        let mut open: Vec<_> = row.lines.iter().filter(|line| !line.taken).collect();
        open.sort_by_key(|line| line.operation);
        self.0.add(Event::Scrapped(Loss {
            job,
            step,
            at,
            units,
            quantity: row.quantity,
            left: row.units(),
            needs: open.iter().map(|line| line.needed).collect(),
        }));
        self.0.add(Event::Ended(id, step, at));
        Ok(())
    }

    fn ship(
        &mut self,
        world: &mut World,
        sale: SaleId,
        at: SchedTime,
    ) -> Result<Decimal, SimError> {
        let mrp_core::DemandRef::SalesOrderLine(line) = &world.sales()[sale.0].order.demand else {
            unreachable!("the plants have only sales lines")
        };
        self.0.add(Event::Shipped(line.clone()));
        NoObserver.ship(world, sale, at)
    }
}

/// Runs a plant and returns every event. Orders wait for lost units.
pub fn record(plant: &PlantInputs, events: Option<&RandomEvents>) -> Result<Vec<Event>, SimError> {
    let settings = &plant.settings;
    let policy = &settings.policies[0];
    let log = Log {
        events: RefCell::default(),
        now: Cell::new(SchedTime(0)),
        schedule: RefCell::default(),
    };
    let mut office = Office {
        planner: PolicyPlanner::new(
            &plant.factory,
            &plant.inputs,
            &plant.horizons,
            settings.conditions[0].known_days(),
            policy,
            &log,
        )?,
        log: &log,
    };
    let dates: Vec<_> = settings.replan_dates(policy).collect();
    let schedule_dates: Vec<_> = settings.schedule_dates(policy).collect();
    let release = ReleaseRule::new(policy, &plant.inputs.snapshot);
    let trial = TrialPlan {
        scope: policy.material_scope,
        release: &release,
        replan_dates: &dates,
        schedule_dates: &schedule_dates,
        counted_from: settings.counted_from().expect("a date of the calendar"),
        end_date: settings.end_date().expect("a date of the calendar"),
        last_date: settings.last_date().expect("a date of the calendar"),
        events,
        short_production: false,
    };
    simulate(
        &plant.factory.factory(),
        &trial,
        World::new(plant.inputs.opening.clone())?,
        &mut office,
        &mut Floor(&log),
    )?;
    Ok(log.events.into_inner())
}
