//! Runs a plant in the simulation and keeps every plan for the check between two runs.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use mrp_core::{
    CompactPlanningResult, DemandRef, ExtKey, OrderType, PlannedOrderId, PlanningSnapshot,
    PoolNodeKey,
};
use rust_decimal::Decimal;
use sched_core::{SchedTime, SchedulingSnapshot};

use super::changes::{Day, Hours, NeedView, OrderView, PegView, Place, PlanView, Progress, User};
use super::plant::PlantInputs;
use crate::assign::NewPlan;
use crate::engine::{NoObserver, Observer, PartUse, Planner, RandomEvents, TrialPlan, simulate};
use crate::ids::{JobId, PegSupply, PurchaseId, SupplyKey, TransferId, WorkRef};
use crate::planner::{PlanWatch, PolicyPlanner, Stage};
use crate::release::ReleaseRule;
use crate::stations::Schedule;
use crate::world::{Job, OperationStatus, Purchase, Transfer, World};
use crate::{SimError, error};

/// One run of a plant.
#[derive(Debug)]
pub struct Followed {
    /// Every plan with the work since the plan before it.
    pub days: Vec<Day>,
    /// Input of MRP for each plan.
    pub inputs: Vec<PlanningSnapshot>,
    /// Last state of the factory.
    pub world: World,
    /// Releases after the final plan.
    pub last_progress: Progress,
    /// Planned receipt and actual operation times of completed jobs.
    pub completed: BTreeMap<String, (NaiveDate, SchedTime, SchedTime)>,
}

/// Runs a plant without random events and keeps every plan.
///
/// `sales` gives the name of each sales line.
///
/// # Errors
///
/// Returns the errors of the simulation.
pub fn follow(plant: &PlantInputs, sales: &BTreeMap<String, String>) -> Result<Followed, SimError> {
    follow_with(plant, sales, None)
}

/// Runs a plant with these random events and keeps every plan.
///
/// # Errors
///
/// Returns the errors of the simulation.
pub fn follow_with(
    plant: &PlantInputs,
    sales: &BTreeMap<String, String>,
    events: Option<&RandomEvents>,
) -> Result<Followed, SimError> {
    follow_trial(plant, sales, events, false, false, Change::None)
}

/// Runs a plant with short production. Orders get smaller if units below them are lost.
///
/// # Errors
///
/// Returns the errors of the simulation.
pub fn follow_short(
    plant: &PlantInputs,
    sales: &BTreeMap<String, String>,
    events: Option<&RandomEvents>,
) -> Result<Followed, SimError> {
    follow_trial(plant, sales, events, true, false, Change::None)
}

/// Releases only the first lot of each group on each plan.
///
/// # Errors
///
/// Returns the errors of the simulation.
pub fn follow_first(
    plant: &PlantInputs,
    sales: &BTreeMap<String, String>,
) -> Result<Followed, SimError> {
    follow_trial(plant, sales, None, false, true, Change::None)
}

/// One change in a plant.
#[derive(Debug, Clone, Copy)]
pub enum Change {
    /// No change.
    None,
    /// Add the last sale on this date.
    Add(NaiveDate),
    /// Cancel on the first date the sale due on the second.
    Cancel(NaiveDate, NaiveDate),
    /// Shift one released job in the schedule read by MRP.
    Move(i64),
}

/// Follows a plant with one change.
///
/// # Errors
/// Returns errors from the simulation.
pub fn follow_change(
    plant: &PlantInputs,
    sales: &BTreeMap<String, String>,
    change: Change,
) -> Result<Followed, SimError> {
    follow_trial(plant, sales, None, false, false, change)
}

fn follow_trial(
    plant: &PlantInputs,
    sales: &BTreeMap<String, String>,
    events: Option<&RandomEvents>,
    short_production: bool,
    first_only: bool,
    change: Change,
) -> Result<Followed, SimError> {
    let settings = &plant.settings;
    let policy = &settings.policies[0];
    let names = Names { plant, sales };
    let seen = RefCell::new(Seen::default());
    let progress = RefCell::new(Progress::default());
    let mut follower = Follower {
        change,
        planner: PolicyPlanner::new(
            &plant.factory,
            &plant.inputs,
            &plant.horizons,
            settings.conditions[0].known_days(),
            policy,
            Watch { names, seen: &seen },
        )?,
        names,
        seen: &seen,
        progress: &progress,
        open: None,
        transfers: BTreeMap::new(),
        days: Vec::new(),
        inputs: Vec::new(),
    };
    let dates: Vec<_> = settings.replan_dates(policy).collect();
    let schedule_dates: Vec<_> = settings.schedule_dates(policy).collect();
    let mut release = ReleaseRule::new(policy, &plant.inputs.snapshot);
    release.first_only = first_only;
    let outside = || error::outside_clock("the end of the run");
    let trial = TrialPlan {
        scope: policy.material_scope,
        release: &release,
        replan_dates: &dates,
        schedule_dates: &schedule_dates,
        counted_from: settings.counted_from().ok_or_else(outside)?,
        end_date: settings.end_date().ok_or_else(outside)?,
        last_date: settings.last_date().ok_or_else(outside)?,
        events,
        short_production,
    };
    let mut completed = BTreeMap::new();
    let mut opening = plant.inputs.opening.clone();
    let extra = if matches!(change, Change::Add(_)) {
        opening.sales.pop()
    } else {
        None
    };
    let ended = simulate(
        &plant.factory.factory(),
        &trial,
        World::new(opening)?,
        &mut follower,
        &mut Reporter(&progress, &mut completed, change, extra),
    )?;
    Ok(Followed {
        days: follower.days,
        inputs: follower.inputs,
        world: ended.world,
        last_progress: progress.take(),
        completed,
    })
}

/// Reads a plan as if it stood alone, without real orders and without a schedule.
///
/// # Errors
///
/// Returns the errors of the names of the plant.
pub fn view_alone(
    plant: &PlantInputs,
    sales: &BTreeMap<String, String>,
    date: NaiveDate,
    result: &CompactPlanningResult<'_>,
) -> Result<PlanView, SimError> {
    let mut rows = Names { plant, sales }.read(result)?;
    // The real orders are absent here, so a need of such an order leads nowhere.
    let known: Vec<_> = rows.planned.iter().map(|order| order.id.clone()).collect();
    rows.needs.retain(|need| match &need.user {
        User::Sale(_) => true,
        User::Order(id) => known.contains(id),
    });
    let needs: Vec<_> = rows.needs.iter().map(|need| need.id.clone()).collect();
    rows.pegs.retain(|peg| needs.contains(&peg.need));
    Ok(PlanView::new(
        date,
        (rows.planned, Vec::new()),
        &rows.needs,
        &rows.pegs,
        Vec::new(),
        rows.open_hours,
    ))
}

fn planned(id: PlannedOrderId) -> String {
    format!("PLAN-{}", id.0)
}

fn real(supply: SupplyKey) -> String {
    match supply {
        SupplyKey::Planned(id) => planned(id),
        SupplyKey::Purchase(id) => format!("PO-{id}"),
        SupplyKey::Job(id) => format!("WO-{id}"),
        SupplyKey::Transfer(id) => format!("TO-{id}"),
    }
}

#[derive(Debug, Clone, Copy)]
struct Names<'a> {
    plant: &'a PlantInputs,
    sales: &'a BTreeMap<String, String>,
}

/// Rows of the last plan that need no state of the factory.
#[derive(Debug, Default)]
struct Seen {
    input: Option<PlanningSnapshot>,
    planned: Vec<OrderView>,
    needs: Vec<NeedView>,
    pegs: Vec<PegView>,
    open_hours: Hours,
    schedule: Option<SchedulingSnapshot>,
}

impl Names<'_> {
    fn place(&self, node: &PoolNodeKey) -> Result<Place, SimError> {
        let names = &self.plant.factory.names;
        let item = names.items.get(&node.item_id);
        let site = names.sites.get(&node.site_location_id);
        item.cloned()
            .zip(site.cloned())
            .ok_or_else(|| error::invalid_start(format!("{node:?} has no name")))
    }

    fn part(&self, node: &PoolNodeKey) -> Result<String, SimError> {
        let (item, site) = self.place(node)?;
        Ok(format!("{item}@{site}"))
    }

    fn station(&self, id: &ExtKey) -> Result<String, SimError> {
        let capacity = self.plant.inputs.snapshot.capacity.as_ref();
        let center = capacity.and_then(|input| input.work_centers.get(id));
        center
            .map(|center| center.number.clone())
            .ok_or_else(|| error::invalid_start(format!("{} has no hours", id.0)))
    }

    fn read(&self, result: &CompactPlanningResult<'_>) -> Result<Seen, SimError> {
        let mut seen = Seen::default();
        let mut hours = BTreeMap::<PlannedOrderId, Hours>::new();
        for row in result.planned_order_loads() {
            let slot = (self.station(&row.work_center_id)?, row.load_date);
            let hours = hours.entry(row.planned_order_id).or_default();
            *hours.entry(slot).or_default() += row.load_s;
        }
        for order in result.planned_orders() {
            seen.planned.push(OrderView {
                id: planned(order.id),
                place: self.place(order.node)?,
                order_type: order.order_type,
                source: order.item_source_id.0.clone(),
                quantity: order.quantity,
                release_date: order.release_date,
                receipt_date: order.receipt_date,
                due_at: order.receipt_date.into(),
                parts: BTreeMap::new(),
                hours: hours.remove(&order.id).unwrap_or_default(),
                split_index: order.split_index,
                need_date: None,
                group_need: None,
                needed: Decimal::ZERO,
                needs: BTreeSet::new(),
                users: BTreeSet::new(),
                lot: 0,
            });
        }
        for need in result.requirements() {
            let unknown = || error::invalid_plan(format!("{:?} is unknown", need.demand));
            let user = match &*need.demand {
                DemandRef::PlannedWorkOrder(id) => {
                    let order = seen
                        .planned
                        .iter_mut()
                        .find(|order| order.id == planned(*id));
                    let order = order.ok_or_else(unknown)?;
                    let part = self.part(need.node)?;
                    *order.parts.entry(part).or_default() += need.required_qty;
                    User::Order(planned(*id))
                }
                DemandRef::PlannedTransferOrder(id) => User::Order(planned(*id)),
                DemandRef::WorkOrderOperationLine(line) => {
                    let (job, _) = JobId::from_line_key(line).ok_or_else(unknown)?;
                    User::Order(real(SupplyKey::Job(job)))
                }
                DemandRef::TransferOrderLine(id) => {
                    let id = TransferId::from_key(id).ok_or_else(unknown)?;
                    User::Order(real(SupplyKey::Transfer(id)))
                }
                DemandRef::SalesOrderLine(line) => {
                    User::Sale(self.sales.get(&line.0).cloned().ok_or_else(unknown)?)
                }
                _ => return Err(unknown()),
            };
            seen.needs.push(NeedView {
                id: need.id.0.to_string(),
                place: self.place(need.node)?,
                need_date: need.need_date,
                user,
            });
        }
        for peg in result.peggings() {
            let supply = PegSupply::from_ref(&peg.supply)
                .ok_or_else(|| error::invalid_plan(format!("{:?} is unknown", peg.supply)))?;
            if let PegSupply::Order(order) = supply {
                seen.pegs.push(PegView {
                    need: peg.requirement_id.0.to_string(),
                    order: real(order),
                    quantity: peg.pegged_qty,
                });
            }
        }
        for row in result
            .capacity_loads()
            .iter()
            .filter(|row| row.existing_s > 0)
        {
            let slot = (self.station(&row.work_center_id)?, row.load_date);
            seen.open_hours.insert(slot, row.existing_s);
        }
        Ok(seen)
    }

    fn time(&self, at: SchedTime) -> NaiveDateTime {
        NaiveDateTime::from(self.plant.settings.start_date) + TimeDelta::seconds(at.0)
    }

    // `dates` has the planned dates of each transfer that left.
    fn released(
        &self,
        world: &World,
        dates: &BTreeMap<TransferId, (NaiveDate, NaiveDate)>,
    ) -> Result<Vec<OrderView>, SimError> {
        let mut rows = Vec::new();
        for (id, job) in world.jobs() {
            let mut parts = BTreeMap::<_, Decimal>::new();
            for line in &job.lines {
                *parts.entry(self.part(&line.node)?).or_default() += line.planned;
            }
            rows.push(OrderView {
                order_type: OrderType::Work,
                source: job.item_source_id.0.clone(),
                quantity: job.quantity,
                release_date: job.release_date,
                receipt_date: job.receipt_date,
                due_at: self.time(job.due_at),
                parts,
                ..self.moving(SupplyKey::Job(*id), &job.node)?
            });
        }
        for (id, row) in world.purchases() {
            let source = row.item_source_id.as_ref();
            rows.push(OrderView {
                order_type: OrderType::Purchase,
                source: source.map(|id| id.0.clone()).unwrap_or_default(),
                quantity: row.quantity,
                release_date: row.issue_date.unwrap_or_default(),
                receipt_date: row.promised_date,
                due_at: row.promised_date.into(),
                ..self.moving(SupplyKey::Purchase(*id), &row.node)?
            });
        }
        for (id, row) in world.ordered() {
            rows.push(OrderView {
                order_type: OrderType::Transfer,
                source: row.item_source_id.0.clone(),
                quantity: row.quantity,
                release_date: row.release_date,
                receipt_date: row.receipt_date,
                due_at: row.receipt_date.into(),
                ..self.moving(SupplyKey::Transfer(*id), &row.node)?
            });
        }
        for (id, row) in world.transfers() {
            // A late departure moves the promise, but not the order.
            let real = || {
                let day = |at| self.time(at).date();
                (day(row.dispatched_at), day(row.promised_arrival_at))
            };
            let (release_date, receipt_date) = dates.get(id).copied().unwrap_or_else(real);
            rows.push(OrderView {
                order_type: OrderType::Transfer,
                source: row.item_source_id.0.clone(),
                quantity: row.quantity,
                release_date,
                receipt_date,
                due_at: receipt_date.into(),
                ..self.moving(SupplyKey::Transfer(*id), &row.node)?
            });
        }
        Ok(rows)
    }

    // The common values of a real order. The caller replaces the others.
    fn moving(&self, id: SupplyKey, node: &PoolNodeKey) -> Result<OrderView, SimError> {
        Ok(OrderView {
            id: real(id),
            place: self.place(node)?,
            order_type: OrderType::Work,
            source: String::new(),
            quantity: Decimal::ZERO,
            release_date: NaiveDate::MIN,
            receipt_date: NaiveDate::MIN,
            due_at: NaiveDateTime::MIN,
            parts: BTreeMap::new(),
            hours: Hours::new(),
            split_index: 0,
            need_date: None,
            group_need: None,
            needed: Decimal::ZERO,
            needs: BTreeSet::new(),
            users: BTreeSet::new(),
            lot: 0,
        })
    }
}

struct Watch<'a> {
    names: Names<'a>,
    seen: &'a RefCell<Seen>,
}

impl PlanWatch for Watch<'_> {
    #[expect(clippy::expect_used, reason = "a fixture stops the test")]
    fn stage(&self, _: NaiveDate, stage: Stage<'_>) {
        match stage {
            Stage::Mrp(input) => self.seen.borrow_mut().input = Some(input.clone()),
            Stage::Plan(result) => {
                let input = self.seen.borrow_mut().input.take();
                let rows = self.names.read(result).expect("a plan of this plant");
                *self.seen.borrow_mut() = Seen { input, ..rows };
            }
            Stage::Schedule(input) => self.seen.borrow_mut().schedule = Some(input.clone()),
            Stage::MrpInput | Stage::ScheduleInput | Stage::Factory(_) => {}
        }
    }
}

struct Follower<'a> {
    change: Change,
    planner: PolicyPlanner<'a, Watch<'a>>,
    names: Names<'a>,
    seen: &'a RefCell<Seen>,
    progress: &'a RefCell<Progress>,
    open: Option<Open>,
    transfers: BTreeMap<TransferId, (NaiveDate, NaiveDate)>,
    days: Vec<Day>,
    inputs: Vec<PlanningSnapshot>,
}

/// Rows of a plan that waits for its schedule.
struct Open {
    date: NaiveDate,
    seen: Seen,
    released: Vec<OrderView>,
    progress: Progress,
}

impl Planner for Follower<'_> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<NewPlan, SimError> {
        let mut moved;
        let world = if let Change::Move(days) = self.change
            && let Some((&id, _)) = world.jobs().iter().find(|(_, j)| {
                j.operations[0]
                    .scheduled_start_at
                    .is_some_and(|at| at > now)
            }) {
            moved = world.clone();
            moved.shift_schedule(id, days);
            self.change = Change::None;
            &moved
        } else {
            world
        };
        let plan = self.planner.plan(date, now, world)?;
        let mut seen = self.seen.take();
        // The due time of the planned lot and not the one of its later job, so the next plan
        // shows whether the release kept it.
        let due = plan.lots.iter();
        let due = due.filter_map(|lot| Some((planned(lot.id), lot.due_at?)));
        let due: BTreeMap<_, _> = due.collect();
        for row in &mut seen.planned {
            if let Some(due) = due.get(&row.id) {
                row.due_at = self.names.time(*due);
            }
        }
        let mut progress = self.progress.take();
        // The next progress also needs the orders that lost units before.
        self.progress
            .borrow_mut()
            .reduced
            .clone_from(&progress.reduced);
        // An order without units ends before its start, and nobody else reports it.
        let released = self.names.released(world, &self.transfers)?;
        let open: BTreeSet<_> = released.iter().map(|row| &row.id).collect();
        let gone = progress.reduced.iter().filter(|id| !open.contains(id));
        progress.finished.extend(gone.cloned());
        self.open = Some(Open {
            date,
            seen,
            released,
            progress,
        });
        Ok(plan)
    }

    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError> {
        let answer = self.planner.schedule(date, now, world)?;
        let ordered = world.ordered().iter();
        self.transfers
            .extend(ordered.map(|(id, row)| (*id, (row.release_date, row.receipt_date))));
        let schedule = self.seen.borrow_mut().schedule.take();
        // A day with only a schedule has no new plan to compare.
        let Some(open) = self.open.take() else {
            return Ok(answer);
        };
        let mut orders = schedule.map(|input| input.orders).unwrap_or_default();
        // The same order as in the scheduler with the due date rule.
        orders.sort_by(|a, b| (a.due_at, &a.durable_key).cmp(&(b.due_at, &b.durable_key)));
        let waiting = orders.iter().filter_map(|order| {
            let work = WorkRef::from_order_ref(&order.order_ref)?;
            if let WorkRef::Job(job) = work {
                let steps = &world.jobs()[&job].operations;
                if steps
                    .iter()
                    .any(|step| step.status != OperationStatus::Waiting)
                {
                    return None;
                }
            }
            Some(match work {
                WorkRef::Planned(lot) => planned(lot),
                WorkRef::Job(job) => real(SupplyKey::Job(job)),
            })
        });
        let seen = open.seen;
        self.days.push(Day {
            view: PlanView::new(
                open.date,
                (seen.planned, open.released),
                &seen.needs,
                &seen.pegs,
                waiting.collect(),
                seen.open_hours,
            ),
            progress: open.progress,
        });
        self.inputs.extend(seen.input);
        Ok(answer)
    }

    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.planner.part_use(source, path)
    }
}

/// Reports what the factory did since the last plan.
struct Reporter<'a>(
    &'a RefCell<Progress>,
    &'a mut BTreeMap<String, (NaiveDate, SchedTime, SchedTime)>,
    Change,
    Option<crate::world::OpenSale>,
);

impl Reporter<'_> {
    fn became(&self, lot: PlannedOrderId, order: SupplyKey) {
        let mut progress = self.0.borrow_mut();
        progress.released.insert(planned(lot), real(order));
    }

    fn ended(&self, order: SupplyKey) {
        self.0.borrow_mut().finished.insert(real(order));
    }
}

impl Observer for Reporter<'_> {
    fn change_sales(&mut self, date: NaiveDate, world: &mut World) -> bool {
        match self.2 {
            Change::Add(d) if d == date => {
                let Some(order) = self.3.take() else {
                    return false;
                };
                world.add_sale(order);
            }
            Change::Cancel(d, due) if d == date => world.cancel_sale(due),
            _ => return false,
        }
        true
    }
    fn reduced(&mut self, order: SupplyKey) {
        self.0.borrow_mut().reduced.insert(real(order));
    }

    fn place_purchase(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
        issue_date: NaiveDate,
    ) -> Result<PurchaseId, SimError> {
        let id = NoObserver.place_purchase(world, lot, issue_date)?;
        self.became(lot, SupplyKey::Purchase(id));
        Ok(id)
    }

    fn receive_purchase(
        &mut self,
        world: &mut World,
        id: PurchaseId,
        usable_at: SchedTime,
    ) -> Result<Purchase, SimError> {
        self.ended(SupplyKey::Purchase(id));
        NoObserver.receive_purchase(world, id, usable_at)
    }

    fn order_transfer(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
    ) -> Result<TransferId, SimError> {
        let id = NoObserver.order_transfer(world, lot)?;
        self.became(lot, SupplyKey::Transfer(id));
        Ok(id)
    }

    fn receive_transfer(
        &mut self,
        world: &mut World,
        id: TransferId,
        usable_at: SchedTime,
    ) -> Result<Transfer, SimError> {
        self.ended(SupplyKey::Transfer(id));
        NoObserver.receive_transfer(world, id, usable_at)
    }

    fn create_job(&mut self, world: &mut World, lot: PlannedOrderId) -> Result<JobId, SimError> {
        let id = NoObserver.create_job(world, lot)?;
        self.became(lot, SupplyKey::Job(id));
        Ok(id)
    }

    fn finish_job(
        &mut self,
        world: &mut World,
        job: JobId,
        good: Decimal,
        usable_at: SchedTime,
    ) -> Result<Job, SimError> {
        let row = &world.jobs()[&job];
        let times = row.operations.iter().filter_map(|op| match &op.status {
            OperationStatus::Done(t) => Some((t.start_at, t.end_at)),
            _ => None,
        });
        if let Some(start) = times.clone().map(|t| t.0).min()
            && let Some(end) = times.map(|t| t.1).max()
        {
            self.1
                .insert(real(SupplyKey::Job(job)), (row.receipt_date, start, end));
        }
        self.ended(SupplyKey::Job(job));
        NoObserver.finish_job(world, job, good, usable_at)
    }
}
