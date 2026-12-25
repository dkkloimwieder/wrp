//! A second and simple comparison of two plans, without `sim_core::fixture::changes`.
//!
//! It reads the plan that the factory gets and the real orders of the factory. For each
//! pair of plans it compares sorted lists of the planned orders that did not become real,
//! each real order with the planned lot behind it, and the waiting jobs in the exact order
//! of the scheduler. It gives no reasons.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{ExtKey, OrderType, PlannedOrderId, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::{SchedTime, SchedulingSnapshot};
use sim_core::SimError;
use sim_core::assign::{NewPlan, PlannedLot};
use sim_core::engine::{NoObserver, Observer, PartUse, Planner, TrialPlan, simulate};
use sim_core::fixture::plant::PlantInputs;
use sim_core::ids::{JobId, PurchaseId, SupplyKey, TransferId, WorkRef};
use sim_core::planner::{PlanWatch, PolicyPlanner, Stage};
use sim_core::release::ReleaseRule;
use sim_core::stations::Schedule;
use sim_core::world::{Job, OperationStatus, World};

/// Values of an order that must not change: item, site and pool, source, units, dates, and
/// for a work order the due time, the parts with their need dates and the booked hours.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Facts {
    node: PoolNodeKey,
    source: String,
    quantity: Decimal,
    dates: Vec<NaiveDate>,
    due_at: Option<SchedTime>,
    work: String,
}

/// What the comparison found.
#[derive(Debug, Default)]
pub struct Found {
    /// Planned orders and waiting jobs that were in both plans.
    pub compared: usize,
    pub faults: Vec<String>,
}

#[derive(Default)]
struct Plan {
    date: NaiveDate,
    lots: BTreeMap<PlannedOrderId, (OrderType, Facts)>,
    real: BTreeMap<SupplyKey, Facts>,
    became: BTreeMap<PlannedOrderId, SupplyKey>,
    waiting: Vec<JobId>,
}

#[derive(Default)]
struct Log {
    plans: Vec<Plan>,
    schedule: Option<SchedulingSnapshot>,
}

fn facts(
    node: &PoolNodeKey,
    source: &str,
    quantity: Decimal,
    dates: &[NaiveDate],
    work: String,
) -> Facts {
    Facts {
        node: node.clone(),
        source: source.to_owned(),
        quantity: quantity.normalize(),
        dates: dates.to_vec(),
        due_at: None,
        work,
    }
}

fn of_lot(lot: &PlannedLot) -> Facts {
    let parts = lot.lines.iter();
    let parts = parts.map(|row| (row.node.clone(), row.quantity.normalize(), row.need_date));
    let parts: BTreeSet<_> = parts.collect();
    let work = match lot.due_at {
        Some(_) => format!("{parts:?} {:?}", lot.booked),
        None => String::new(),
    };
    let dates = [lot.release_date, lot.receipt_date];
    let row = facts(&lot.node, &lot.item_source_id.0, lot.quantity, &dates, work);
    Facts {
        due_at: lot.due_at,
        ..row
    }
}

fn of_job(job: &Job) -> Facts {
    let parts = job.lines.iter();
    let parts = parts.map(|row| (row.node.clone(), row.planned.normalize(), row.need_date));
    let parts: BTreeSet<_> = parts.collect();
    let work = format!("{parts:?} {:?}", job.booked);
    let dates = [job.release_date, job.receipt_date];
    let row = facts(&job.node, &job.item_source_id.0, job.quantity, &dates, work);
    Facts {
        due_at: Some(job.due_at),
        ..row
    }
}

// Jobs, waiting transfers and purchases. A purchase can go out before its own release date.
fn real_orders(world: &World) -> BTreeMap<SupplyKey, Facts> {
    let mut rows = BTreeMap::new();
    for (id, job) in world.jobs() {
        rows.insert(SupplyKey::Job(*id), of_job(job));
    }
    for (id, row) in world.ordered() {
        let dates = [row.release_date, row.receipt_date];
        let source = &row.item_source_id.0;
        let row = facts(&row.node, source, row.quantity, &dates, String::new());
        rows.insert(SupplyKey::Transfer(*id), row);
    }
    for (id, row) in world.purchases() {
        let source = row.item_source_id.as_ref().map_or("", |id| &id.0);
        let dates = [row.promised_date];
        let row = facts(&row.node, source, row.quantity, &dates, String::new());
        rows.insert(SupplyKey::Purchase(*id), row);
    }
    rows
}

struct Watch<'a>(&'a RefCell<Log>);

impl PlanWatch for Watch<'_> {
    fn stage(&self, _: NaiveDate, stage: Stage<'_>) {
        if let Stage::Schedule(input) = stage {
            self.0.borrow_mut().schedule = Some(input.clone());
        }
    }
}

struct Follower<'a> {
    planner: PolicyPlanner<'a, Watch<'a>>,
    log: &'a RefCell<Log>,
    whole_groups: bool,
}

impl Planner for Follower<'_> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<NewPlan, SimError> {
        let mut plan = self.planner.plan(date, now, world)?;
        let lots = plan
            .lots
            .iter()
            .map(|lot| (lot.id, (lot.order_type, of_lot(lot))));
        self.log.borrow_mut().plans.push(Plan {
            date,
            lots: lots.collect(),
            real: real_orders(world),
            ..Plan::default()
        });
        if !self.whole_groups {
            for lot in &mut plan.lots {
                lot.group = None;
            }
        }
        Ok(plan)
    }

    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError> {
        let schedule = self.planner.schedule(date, now, world)?;
        let mut log = self.log.borrow_mut();
        let input = log.schedule.take();
        let mut orders = input.map(|input| input.orders).unwrap_or_default();
        orders.sort_by(|a, b| (a.due_at, &a.durable_key).cmp(&(b.due_at, &b.durable_key)));
        let waiting = orders.iter().filter_map(|order| {
            let Some(WorkRef::Job(id)) = WorkRef::from_order_ref(&order.order_ref) else {
                return None;
            };
            let steps = &world.jobs()[&id].operations;
            let waits = steps
                .iter()
                .all(|row| row.status == OperationStatus::Waiting);
            waits.then_some(id)
        });
        if let Some(plan) = log.plans.last_mut().filter(|plan| plan.date == date) {
            plan.waiting = waiting.collect();
        }
        Ok(schedule)
    }

    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.planner.part_use(source, path)
    }
}

struct Releases<'a>(&'a RefCell<Log>);

impl Releases<'_> {
    fn became(&self, lot: PlannedOrderId, order: SupplyKey) {
        if let Some(plan) = self.0.borrow_mut().plans.last_mut() {
            plan.became.insert(lot, order);
        }
    }
}

impl Observer for Releases<'_> {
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

    fn order_transfer(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
    ) -> Result<TransferId, SimError> {
        let id = NoObserver.order_transfer(world, lot)?;
        self.became(lot, SupplyKey::Transfer(id));
        Ok(id)
    }

    fn create_job(&mut self, world: &mut World, lot: PlannedOrderId) -> Result<JobId, SimError> {
        let id = NoObserver.create_job(world, lot)?;
        self.became(lot, SupplyKey::Job(id));
        Ok(id)
    }
}

/// Runs a plant without events and compares each plan with the one before it.
///
/// Without `whole_groups`, the factory releases only the lots inside the window.
pub fn compare(plant: &PlantInputs, whole_groups: bool) -> Result<Found, SimError> {
    let settings = &plant.settings;
    let policy = &settings.policies[0];
    let log = RefCell::new(Log::default());
    let known = settings.conditions[0].known_days();
    let mut planner = Follower {
        planner: PolicyPlanner::new(
            &plant.factory,
            &plant.inputs,
            &plant.horizons,
            known,
            policy,
            Watch(&log),
        )?,
        log: &log,
        whole_groups,
    };
    let last = settings.start_date + chrono::Days::new(settings.simulated_days());
    simulate(
        &plant.factory.factory(),
        &TrialPlan {
            scope: policy.material_scope,
            release: &ReleaseRule::new(policy, &plant.inputs.snapshot),
            replan_dates: &settings.replan_dates(policy).collect::<Vec<_>>(),
            schedule_dates: &settings.schedule_dates(policy).collect::<Vec<_>>(),
            counted_from: settings.start_date,
            end_date: last,
            last_date: last,
            events: None,
            short_production: false,
        },
        World::new(plant.inputs.opening.clone())?,
        &mut planner,
        &mut Releases(&log),
    )?;
    drop(planner);
    let mut found = Found::default();
    for [before, after] in log.into_inner().plans.array_windows() {
        two_plans(before, after, &mut found);
    }
    Ok(found)
}

fn two_plans(before: &Plan, after: &Plan, found: &mut Found) {
    let date = after.date;
    let kept = before
        .lots
        .iter()
        .filter(|(id, _)| !before.became.contains_key(id));
    // A late lot is due at its first need. After the release of other late lots, MRP can give
    // it another need, so this due time can change.
    let row = |(_, facts): &(OrderType, Facts)| {
        let mut facts = facts.clone();
        if facts.work.contains("days: {}") {
            facts.due_at = None;
        }
        facts
    };
    let mut kept: Vec<_> = kept.map(|(_, lot)| row(lot)).collect();
    let mut new: Vec<_> = after.lots.values().map(row).collect();
    kept.sort();
    new.sort();
    found.compared += kept.len();
    if kept != new {
        let gone = kept.iter().filter(|row| !new.contains(row));
        let more = new.iter().filter(|row| !kept.contains(row));
        found
            .faults
            .extend(gone.map(|row| format!("{date} only before: {row:?}")));
        found
            .faults
            .extend(more.map(|row| format!("{date} only after: {row:?}")));
        found.faults.push(format!(
            "{date}: {} and {} planned orders",
            kept.len(),
            new.len()
        ));
    }

    let mut known = before.real.clone();
    for (lot, order) in &before.became {
        let (order_type, mut facts) = before.lots[lot].clone();
        if order_type == OrderType::Purchase {
            facts.dates.remove(0);
        }
        known.insert(*order, facts);
    }
    for (order, facts) in &after.real {
        if known.get(order) != Some(facts) {
            let was = known.get(order);
            found
                .faults
                .push(format!("{date} {order:?} was {was:?} and is {facts:?}"));
        }
    }

    let both = |list: &[JobId], other: &[JobId]| -> Vec<JobId> {
        list.iter()
            .filter(|id| other.contains(id))
            .copied()
            .collect()
    };
    let (old, new) = (
        both(&before.waiting, &after.waiting),
        both(&after.waiting, &before.waiting),
    );
    found.compared += old.len();
    if old != new {
        found
            .faults
            .push(format!("{date} waiting {old:?} and then {new:?}"));
    }
}
