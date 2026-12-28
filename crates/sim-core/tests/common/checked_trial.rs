//! Public simulation entry point for the small plants.
use crate::checker::{Floor, Report, Watch};
use sim_core::{
    engine::{RandomEvents, TrialPlan, simulate},
    fixture::plant::PlantInputs,
    planner::PolicyPlanner,
    release::ReleaseRule,
    world::World,
};
type Error = Box<dyn std::error::Error>;
pub fn trial(
    input: &PlantInputs,
    name: String,
    events: Option<&RandomEvents>,
) -> Result<Report, Error> {
    changed(input, name, events, Change::None)
}
use chrono::NaiveDate;
use sched_core::SchedTime;
use sim_core::{
    SimError,
    engine::{Observer, PartUse, Planner},
    fixture::follow::Change,
    world::OpenSale,
};
use std::sync::Arc;

struct Sales(Change, Option<OpenSale>);
impl Observer for Sales {
    fn change_sales(&mut self, date: NaiveDate, w: &mut World) -> bool {
        match self.0 {
            Change::Add(d) if d == date => {
                if let Some(order) = self.1.take() {
                    w.add_sale(order)
                } else {
                    return false;
                }
            }
            Change::Cancel(d, due) if d == date => w.cancel_sale(due),
            _ => return false,
        }
        true
    }
}
// Only the MRP read sees the shifted slot. The live floor keeps its schedule.
struct Shift<P>(P, Change);
impl<P: Planner> Planner for Shift<P> {
    fn plan(
        &mut self,
        d: NaiveDate,
        t: SchedTime,
        w: &World,
    ) -> Result<sim_core::assign::NewPlan, SimError> {
        if let Change::Move(days) = self.1
            && let Some((&id, _)) = w.jobs().iter().find(|(_, j)| {
                j.operations
                    .first()
                    .and_then(|o| o.scheduled_start_at)
                    .is_some_and(|at| at > t)
            })
        {
            let mut copy = w.clone();
            copy.shift_schedule(id, days);
            self.1 = Change::None;
            return self.0.plan(d, t, &copy);
        }
        self.0.plan(d, t, w)
    }
    fn schedule(
        &mut self,
        d: NaiveDate,
        t: SchedTime,
        w: &World,
    ) -> Result<sim_core::stations::Schedule, SimError> {
        self.0.schedule(d, t, w)
    }
    fn shows_until(&self, d: NaiveDate) -> Option<NaiveDate> {
        self.0.shows_until(d)
    }
    fn part_use(&self, source: &mrp_core::ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.0.part_use(source, path)
    }
}
pub fn changed(
    input: &PlantInputs,
    name: String,
    events: Option<&RandomEvents>,
    change: Change,
) -> Result<Report, Error> {
    let settings = &input.settings;
    let p = &settings.policies[0];
    let f = &input.factory;
    let watch = Watch::default();
    {
        let mut a = watch.0.borrow_mut();
        a.label = format!("run {name} trial 1");
        a.names = f.names.clone();
        a.quiet = events.is_none();
    }
    let planner = PolicyPlanner::new(
        f,
        &input.inputs,
        &input.horizons,
        settings.conditions[0].known_days(),
        p,
        watch.clone(),
    )?;
    let release = ReleaseRule::new(p, &input.inputs.snapshot);
    let dates: Vec<_> = settings.replan_dates(p).collect();
    let schedules: Vec<_> = settings.schedule_dates(p).collect();
    let plan = TrialPlan {
        scope: p.material_scope,
        release: &release,
        replan_dates: &dates,
        schedule_dates: &schedules,
        counted_from: settings.counted_from().ok_or("start")?,
        end_date: settings.end_date().ok_or("end")?,
        last_date: settings.last_date().ok_or("last")?,
        events,
        short_production: false,
    };
    let mut planner = Shift(planner, change);
    let mut opening = input.inputs.opening.clone();
    let extra = if matches!(change, Change::Add(_)) {
        Some(opening.sales.pop().ok_or("missing extra sale")?)
    } else {
        None
    };
    let w = World::new(opening)?;
    let mut floor = Floor::new(Sales(change, extra), watch.clone(), &w);
    floor.factory(f, p.material_scope);
    simulate(&f.factory(), &plan, w, &mut planner, &mut floor)?;
    Ok(std::mem::take(&mut watch.0.borrow_mut().report))
}
