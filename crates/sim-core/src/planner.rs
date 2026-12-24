//! The planner of a policy, with the real MRP and the real scheduler.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{CompactPlanningResult, PlanningSnapshot, plan_compact};
use rust_decimal::Decimal;
use sched_core::{SchedTime, SchedulingResult, SchedulingSnapshot, schedule, verify_schedule};

use crate::assign::{NewPlan, read_plan};
use crate::calendar::Horizon;
use crate::engine::Planner;
use crate::input::{FactoryData, PlanningInputs};
use crate::plan_input::PlanInput;
use crate::sched_input::{SchedInput, Times};
use crate::settings::Policy;
use crate::shop::Shop;
use crate::stations::Schedule;
use crate::world::{Job, JobLine, World};
use crate::{SimError, error};

const DAY_S: u64 = 86_400;

/// A step of one replan that begins now, with the result of the step before it.
///
/// The factory works from the last step of a replan to the next replan.
#[derive(Debug, Clone, Copy)]
pub enum Stage<'a> {
    /// Builds the input of MRP.
    MrpInput,
    /// Calculates the plan from this input.
    Mrp(&'a PlanningSnapshot),
    /// Reads the plan and builds the input of the scheduler.
    ScheduleInput(&'a CompactPlanningResult<'a>),
    /// Calculates the schedule from this input.
    Schedule(&'a SchedulingSnapshot),
    /// Returns to the factory with this schedule.
    Factory(&'a SchedulingResult),
}

/// Follows the plans of one trial, for example to measure their time.
///
/// The simulation itself reads no clock.
pub trait PlanWatch {
    /// Whether the trial must end before the next plan.
    fn is_stopped(&self) -> bool {
        false
    }

    /// Sees the begin of each step of a replan.
    #[expect(unused_variables, reason = "the names explain the empty default")]
    fn stage(&self, date: NaiveDate, stage: Stage<'_>) {}
}

/// A watch that never stops the trial and looks at nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoWatch;

impl PlanWatch for NoWatch {}

/// Plans one trial of a policy.
///
/// The master data is copied once. Each plan replaces only the stock, the
/// orders and the demand in it.
#[derive(Debug)]
pub struct PolicyPlanner<'a, W> {
    factory: &'a FactoryData,
    policy: &'a Policy,
    shop: Shop<'a>,
    input: PlanInput<'a>,
    watch: W,
}

impl<'a, W: PlanWatch> PolicyPlanner<'a, W> {
    /// Prepares the planner for a trial that starts with the opening of the inputs.
    ///
    /// `horizons` has the calculation horizon of each planning day. A plan sees a
    /// sale `sales_known_days` before its need date, or always without a value.
    ///
    /// # Errors
    ///
    /// Returns invalid start data if the routes do not contain every BOM line.
    pub fn new(
        factory: &'a FactoryData,
        inputs: &'a PlanningInputs,
        horizons: &'a BTreeMap<NaiveDate, NaiveDate>,
        sales_known_days: Option<u32>,
        policy: &'a Policy,
        watch: W,
    ) -> Result<Self, SimError> {
        Ok(Self {
            factory,
            policy,
            shop: Shop::new(factory, inputs)?,
            input: PlanInput::new(factory, inputs, horizons, sales_known_days, policy)?,
            watch,
        })
    }

    fn plan_with(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
        times: Times,
    ) -> Result<(NewPlan, Schedule), SimError> {
        if self.watch.is_stopped() {
            return Err(error::stopped());
        }
        self.watch.stage(date, Stage::MrpInput);
        self.input.update(&self.shop, date, now, world)?;
        self.watch.stage(date, Stage::Mrp(self.input.snapshot()));
        let result = plan_compact(self.input.snapshot())?;
        self.watch.stage(date, Stage::ScheduleInput(&result));

        let seconds = u64::from(self.policy.display_horizon_days) * DAY_S;
        let input = SchedInput {
            factory: self.factory,
            policy: self.policy,
            input: &self.input,
            shop: &self.shop,
            world,
            horizon: Horizon::new(now, seconds)?,
            times,
        };
        let plan = read_plan(&result, world, &self.factory.routes, |order| {
            input.due_at(self.input.due_date(order)?)
        })?;
        let snapshot = input.build(&result, &plan)?;
        // The scheduler needs much memory, and nothing reads this plan again.
        drop(result);
        self.watch.stage(date, Stage::Schedule(&snapshot));
        let answer = schedule(&snapshot)?;
        if cfg!(debug_assertions) {
            verify_schedule(&snapshot, &answer)?;
        }
        self.watch.stage(date, Stage::Factory(&answer));
        let routes = &self.factory.schedule.operations;
        let schedule = Schedule::read(&snapshot, &answer, input.horizon, &plan, world, routes)?;
        Ok((plan, schedule))
    }

    /// Plans with the dates of the database in place of the exact times.
    ///
    /// The watch sees all inputs and results, so a test can compare them with
    /// the runs on the same database.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [Planner::plan].
    #[cfg(feature = "test-util")]
    pub fn plan_by_date(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<(NewPlan, Schedule), SimError> {
        self.plan_with(date, now, world, Times::Dates)
    }
}

impl<W: PlanWatch> Planner for PolicyPlanner<'_, W> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<(NewPlan, Schedule), SimError> {
        self.plan_with(date, now, world, Times::Exact)
    }

    fn part_use(&self, job: &Job, line: &JobLine) -> Result<(Decimal, Decimal), SimError> {
        self.shop.part_use(job, line)
    }
}
