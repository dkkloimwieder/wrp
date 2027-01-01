//! The planner of a policy, with the real MRP and the real scheduler.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{CompactPlanningResult, ExtKey, PlanningSnapshot, plan_compact};
use sched_core::{SchedTime, SchedulingResult, SchedulingSnapshot, schedule, verify_schedule};

use crate::assign::{NewPlan, read_plan};
use crate::calendar::Horizon;
use crate::engine::{PartUse, Planner};
use crate::input::{FactoryData, PlanningInputs};
use crate::plan_input::PlanInput;
use crate::sched_input::{SchedInput, Times};
use crate::settings::{Policy, ReleasedWorkDates};
use crate::shop::Shop;
use crate::stations::Schedule;
use crate::world::{OpenSale, World};
use crate::{SimError, error};

const DAY_S: u64 = 86_400;

/// A step of a plan or a schedule that begins now, with the result of the step before it.
///
/// The factory works from the last step of a schedule to the next plan or schedule.
#[derive(Debug, Clone, Copy)]
pub enum Stage<'a> {
    /// Builds the input of MRP.
    MrpInput,
    /// Calculates the plan from this input.
    Mrp(&'a PlanningSnapshot),
    /// Reads this plan. The factory then takes it.
    Plan(&'a CompactPlanningResult<'a>),
    /// Builds the input of the scheduler from the state of the factory.
    ///
    /// This is the first step on a day with only a schedule.
    ScheduleInput,
    /// Calculates the schedule from this input.
    Schedule(&'a SchedulingSnapshot),
    /// Returns to the factory with this schedule.
    Factory(&'a SchedulingResult),
}

/// Follows the plans of one trial, for example to measure their time.
///
/// The simulation itself reads no clock.
pub trait PlanWatch {
    /// Whether the trial must end before the next plan or schedule.
    fn is_stopped(&self) -> bool {
        false
    }

    /// Sees the begin of each step of a plan or a schedule.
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

    // Every step asks this first, so a stopped trial ends before its next plan or schedule.
    fn go_on(&self) -> Result<(), SimError> {
        if self.watch.is_stopped() {
            return Err(error::stopped());
        }
        Ok(())
    }

    fn plan_with(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
        times: Times,
    ) -> Result<NewPlan, SimError> {
        self.go_on()?;
        self.watch.stage(date, Stage::MrpInput);
        self.input.update(&self.shop, date, now, world)?;
        self.watch.stage(date, Stage::Mrp(self.input.snapshot()));
        // The result needs much memory, so it ends here.
        let result = plan_compact(self.input.snapshot())?;
        self.watch.stage(date, Stage::Plan(&result));
        let due = self.sched_input(now, world, times)?;
        let first_needs = result.first_needs();
        let mut plan = read_plan(
            &result,
            world,
            &self.factory.routes,
            self.policy.supply_links,
            |order| {
                let first_need = first_needs.get(&order.id).copied();
                due.due_at(self.input.due_date(order, first_need)?)
            },
        )?;
        self.input.complete(&result, &mut plan.lots)?;
        plan.needs
            .extend(self.input.unknown_sales(date, self.policy, world));
        Ok(plan)
    }

    fn sched_input<'b>(
        &'b self,
        now: SchedTime,
        world: &'b World,
        times: Times,
    ) -> Result<SchedInput<'a, 'b>, SimError> {
        let seconds = u64::from(self.policy.display_horizon_days) * DAY_S;
        Ok(SchedInput {
            factory: self.factory,
            policy: self.policy,
            input: &self.input,
            shop: &self.shop,
            world,
            horizon: Horizon::new(now, seconds)?,
            times,
        })
    }

    fn schedule_with(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
        times: Times,
    ) -> Result<Schedule, SimError> {
        self.go_on()?;
        self.watch.stage(date, Stage::ScheduleInput);
        if self.policy.supply_links == sched_core::shared::SupplyLinks::Shared {
            self.input.update_material(&self.shop, date, now, world)?;
        }
        let input = self.sched_input(now, world, times)?;
        let snapshot = input.build()?;
        self.watch.stage(date, Stage::Schedule(&snapshot));
        let answer = schedule(&snapshot)?;
        if cfg!(debug_assertions) {
            verify_schedule(&snapshot, &answer)?;
        }
        self.watch.stage(date, Stage::Factory(&answer));
        let routes = &self.factory.schedule.operations;
        let by_schedule =
            self.policy.effective_released_work_dates() == ReleasedWorkDates::Schedule;
        let hours_by = by_schedule.then_some(&self.factory.clock);
        Schedule::read(&snapshot, &answer, input.horizon, world, routes, hours_by)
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
        let plan = self.plan_with(date, now, world, Times::Dates)?;
        let mut world = world.clone();
        world.apply_plan(plan.clone())?;
        let schedule = self.schedule_with(date, now, &world, Times::Dates)?;
        Ok((plan, schedule))
    }
}

impl<W: PlanWatch> Planner for PolicyPlanner<'_, W> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<NewPlan, SimError> {
        self.plan_with(date, now, world, Times::Exact)
    }

    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError> {
        self.schedule_with(date, now, world, Times::Exact)
    }

    fn knows_sale(&self, sale: &OpenSale, date: NaiveDate) -> bool {
        self.input.knows(sale.need_date, date)
    }

    fn shows_until(&self, date: NaiveDate) -> Option<NaiveDate> {
        self.input.shows_until(date)
    }

    fn operation_yield(&self, source: &ExtKey, operation: usize) -> rust_decimal::Decimal {
        self.factory
            .operation_yields
            .get(source)
            .and_then(|steps| steps.get(operation))
            .copied()
            .unwrap_or(rust_decimal::Decimal::ONE_HUNDRED)
    }
    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.shop.part_use(source, path)
    }
}
