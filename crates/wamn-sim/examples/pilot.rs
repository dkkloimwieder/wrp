//! Measures the plans and schedules of a simulation without storing anything.
//!
//! `cargo run --release -p wamn-sim --example pilot -- --input settings.json --rows days.csv`
//!
//! The run has no extra days, so all results end with the counted days. For each policy,
//! the program prints the lines, the stock, the setup hours, the mean time of each plan
//! and each schedule, and the peak memory.
//!
//! `--changes` compares each plan with the one before it. It counts the planned orders
//! that changed, by the first reason, and tells other quantities from orders with only other
//! dates. The reason Loss counts the real orders that have fewer units than at the plan
//! before. An order without any units left is not there any more, so only the number of
//! reduced orders of the trial has it. Each trial compares its plans in a second thread, so the run waits only for the copy
//! of each plan. The times of the steps do not contain this copy. The program prints both
//! times for each trial.
//!
//! `--lines` writes the result of each sales line in each trial. With a plan on each day, it
//! also has the units that were ready at the end of the need date.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDate;
use clap::Parser;
use mrp_core::{
    CompactPlanningResult, DemandRef, ExtKey, OrderType, PlannedOrderId, PlanningSnapshot,
    PoolNodeKey, SupplyRef,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sched_core::{OrderRef, SchedulingSnapshot, run_s};
use sim_core::charts::{LineResult, LineRow};
use sim_core::fixture::changes::{
    Change, Field, Hours, NeedView, OrderView, PegView, Place, PlanView, Progress, Reason, User,
    changes,
};
use sim_core::planner::Stage;
use sim_core::result::{CaseTrials, TrialValues};
use sim_core::runner::{self, RunWatch, TrialId};
use sqlx::PgPool;
use wamn_sim::{complete_settings, parse_settings, start_data};

/// Days for which the report shows the released work that MRP does not see.
const HIDDEN_DAYS: usize = 14;
const HOUR_S: f64 = 3_600.0;

#[derive(Parser)]
struct Cli {
    /// Write independent checks of each trial to this file.
    #[arg(long)]
    check: Option<PathBuf>,
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    database_url: String,
    /// Settings of the run in JSON.
    #[arg(long)]
    input: PathBuf,
    /// File for one row of each plan and each schedule without a plan.
    #[arg(long)]
    rows: Option<PathBuf>,
    /// File for one row of each sales line and each trial.
    #[arg(long)]
    lines: Option<PathBuf>,
    /// Count the planned orders that change between two plans.
    #[arg(long)]
    changes: bool,
}

/// Steps of a plan and a schedule, in the order of their columns.
const STEPS: [&str; 6] = ["MRP in", "MRP", "read", "sched in", "schedule", "factory"];

/// Planned orders that changed between two plans.
#[derive(Debug, Default, Clone, Copy)]
struct Changed {
    /// Orders with another quantity or source, and new and vanished orders.
    quantities: usize,
    /// Orders with only other dates.
    dates: usize,
}

/// One plan with its schedule, or one schedule alone.
#[derive(Debug, Default, Clone)]
struct Row {
    date: NaiveDate,
    has_plan: bool,
    steps: [Duration; STEPS.len()],
    planned_orders: usize,
    operations: usize,
    /// Seconds of released work that MRP does not see, because its lots are late.
    hidden_s: u64,
    /// Seconds of released work on booked days that are over.
    past_open_s: i64,
    changed: BTreeMap<Reason, Changed>,
}

type LotKey = (PoolNodeKey, NaiveDate, NaiveDate, Decimal, usize);
/// A planned lot of the last plan.
struct Lot {
    id: PlannedOrderId,
    release_date: NaiveDate,
    quantity: Decimal,
}

/// The last plan of a trial.
#[derive(Default)]
struct Last {
    lots: BTreeMap<LotKey, Lot>,
    /// Lots without hours, although their route has rates.
    late: BTreeSet<LotKey>,
    /// Units of the real orders in the input of the plan, by their number.
    real: BTreeMap<String, Decimal>,
}

/// What the watch keeps of one trial.
struct Clock {
    step: usize,
    since: Instant,
    rows: Vec<Row>,
    last: Last,
    /// Real orders in the input of the present plan.
    real: Vec<OrderView>,
    /// Numbers of the real orders that came from a lot of the last plan.
    known: BTreeMap<LotKey, String>,
    /// Numbers of the jobs from late lots.
    late_jobs: BTreeSet<String>,
    /// Units that each open sales line had at the end of its need date.
    ready: BTreeMap<ExtKey, Decimal>,
    names: Names,
    comparison: Option<Comparison>,
    /// Time of the run for the copies of the plans.
    copy: Duration,
    /// Time of the second thread for the comparison.
    compare: Duration,
}

/// The rows of one plan, before the comparison looks for the needs of each order.
struct PlanRows {
    date: NaiveDate,
    orders: (Vec<OrderView>, Vec<OrderView>),
    needs: Vec<NeedView>,
    pegs: Vec<PegView>,
    open_hours: Hours,
}

/// One plan for the second thread.
struct NextPlan {
    /// Position of the plan in the rows of its trial.
    row: usize,
    rows: PlanRows,
    progress: Progress,
}

/// Changed orders by the position of the plan, and the time to find them.
type Compared = (BTreeMap<usize, BTreeMap<Reason, Changed>>, Duration);

/// The second thread of a trial. It compares each plan with the one before it.
struct Comparison {
    plans: SyncSender<NextPlan>,
    thread: JoinHandle<Compared>,
}

impl Comparison {
    fn start() -> Self {
        // Few plans wait at the same time, because each one needs much memory.
        let (plans, next) = sync_channel(2);
        let thread = std::thread::spawn(move || compare_plans(&next));
        Self { plans, thread }
    }

    fn finish(self) -> Compared {
        drop(self.plans);
        let result = self.thread.join();
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

fn compare_plans(plans: &Receiver<NextPlan>) -> Compared {
    let (mut changed, mut time) = (BTreeMap::new(), Duration::ZERO);
    let mut before: Option<PlanView> = None;
    for NextPlan {
        row,
        rows,
        progress,
    } in plans
    {
        let begin = Instant::now();
        let after = PlanView::new(
            rows.date,
            rows.orders,
            &rows.needs,
            &rows.pegs,
            Vec::new(),
            rows.open_hours,
        );
        if let Some(before) = &before {
            changed.insert(row, count_changes(changes(before, &after, &progress)));
        }
        before = Some(after);
        time += begin.elapsed();
    }
    (changed, time)
}

struct Watch {
    count_changes: bool,
    trials: Mutex<BTreeMap<TrialId, Clock>>,
}

impl Watch {
    fn with<T>(&self, trial: TrialId, work: impl FnOnce(&mut Clock) -> T) -> T {
        // Take the clock out, so the threads do not wait for each other.
        let lock = || self.trials.lock().unwrap_or_else(PoisonError::into_inner);
        let clock = lock().remove(&trial);
        let mut clock = clock.unwrap_or_else(|| Clock {
            step: STEPS.len() - 1,
            since: Instant::now(),
            rows: Vec::new(),
            last: Last::default(),
            real: Vec::new(),
            known: BTreeMap::new(),
            late_jobs: BTreeSet::new(),
            ready: BTreeMap::new(),
            names: Names::default(),
            comparison: self.count_changes.then(Comparison::start),
            copy: Duration::ZERO,
            compare: Duration::ZERO,
        });
        let result = work(&mut clock);
        lock().insert(trial, clock);
        result
    }
}

fn external_id(supply: &SupplyRef) -> Option<&ExtKey> {
    match supply {
        SupplyRef::External { id, .. } => Some(id),
        _ => None,
    }
}

/// Short names in place of the long identifiers. The name of a need has all products between
/// the sale and the order, so long names make the comparison slow.
#[derive(Default)]
struct Names(HashMap<String, usize>);

impl Names {
    fn short(&mut self, id: &str) -> String {
        let next = self.0.len();
        let number = match self.0.get(id) {
            Some(number) => *number,
            None => *self.0.entry(id.to_owned()).or_insert(next),
        };
        number.to_string()
    }

    fn place(&mut self, node: &PoolNodeKey) -> Place {
        (
            self.short(&node.item_id.0),
            self.short(&node.site_location_id.0),
        )
    }
}

fn planned(id: PlannedOrderId) -> String {
    format!("PLAN-{}", id.0)
}

/// Finds the units for the open sales with a need date on the day before this plan.
///
/// The plan begins when the need date is over. The stock goes to the sales of the item by need
/// date, priority and key.
fn ready_units(input: &PlanningSnapshot) -> BTreeMap<ExtKey, Decimal> {
    let mut sales = BTreeMap::<_, Vec<_>>::new();
    for row in &input.demands {
        if let DemandRef::SalesOrderLine(line) = &row.demand
            && row.need_date < input.snapshot_date
        {
            let key = (row.need_date, row.priority, &row.durable_key, line);
            sales
                .entry(&row.node)
                .or_default()
                .push((key, row.quantity));
        }
    }
    let mut stock = BTreeMap::<_, Decimal>::new();
    for row in &input.opening_stock {
        *stock.entry(&row.node).or_default() += row.free_qty;
    }
    let mut ready = BTreeMap::new();
    for (node, mut rows) in sales {
        rows.sort_unstable();
        let mut left = stock.get(node).copied().unwrap_or_default();
        for ((need_date, .., line), quantity) in rows {
            let units = quantity.min(left);
            left -= units;
            if need_date.succ_opt() == Some(input.snapshot_date) {
                ready.insert(line.clone(), units);
            }
        }
    }
    ready
}

/// Counts the changed orders by their first reason.
///
/// The view has only the units of a real order. So a real order counts only if it lost units,
/// and a planned order counts with each change.
fn count_changes(found: Vec<Change>) -> BTreeMap<Reason, Changed> {
    let mut quantities = BTreeSet::new();
    let mut orders = BTreeSet::new();
    for change in found {
        if change.root == Reason::Loss || !change.order.ends_with("(released)") {
            if !matches!(change.field, Field::Release | Field::Receipt) {
                quantities.insert(change.order.clone());
            }
            orders.insert((change.root, change.order));
        }
    }
    let mut changed = BTreeMap::<Reason, Changed>::new();
    for (reason, order) in orders {
        let row = changed.entry(reason).or_default();
        if quantities.contains(&order) {
            row.quantities += 1;
        } else {
            row.dates += 1;
        }
    }
    changed
}

/// An order without the values that the comparison of planned orders does not use.
fn order(id: String, place: Place, order_type: OrderType) -> OrderView {
    OrderView {
        id,
        place,
        order_type,
        source: String::new(),
        quantity: Decimal::ZERO,
        release_date: NaiveDate::MIN,
        receipt_date: NaiveDate::MIN,
        due_at: NaiveDate::MIN.into(),
        parts: BTreeMap::new(),
        hours: Hours::new(),
        split_index: 0,
        need_date: None,
        group_need: None,
        needed: Decimal::ZERO,
        needs: BTreeSet::new(),
        users: BTreeSet::new(),
        lot: 0,
    }
}

impl Clock {
    // The real orders of today and the lots of the last plan behind them.
    fn read_input(&mut self, input: &PlanningSnapshot) {
        self.ready.extend(ready_units(input));
        let supplies = input.supplies.iter();
        let real = supplies.map(|row| {
            let place = self.names.place(&row.node);
            OrderView {
                quantity: row.received_qty + row.remaining_qty + row.withheld_qty,
                ..order(row.id.0.clone(), place, OrderType::Work)
            }
        });
        self.real = real.collect();
        self.known.clear();
        let mut counts = BTreeMap::new();
        for past in &input.supplies {
            let Some(d) = past.mrp_dates else {
                continue;
            };
            let units = past.remaining_qty + past.received_qty + past.withheld_qty;
            let n = counts
                .entry((&past.node, d.start, d.due, units))
                .or_insert(0);
            *n += 1;
            let key = (past.node.clone(), d.start, d.due, units, *n);
            let id = &past.id;
            if self.last.lots.contains_key(&key) {
                if self.last.late.contains(&key) {
                    self.late_jobs.insert(id.0.clone());
                }
                self.known.insert(key, id.0.clone());
            }
        }
        let open: BTreeSet<&str> = self.real.iter().map(|row| row.id.as_str()).collect();
        self.late_jobs.retain(|id| open.contains(id.as_str()));
        if let (Some(row), Some(capacity)) = (self.rows.last_mut(), &input.capacity) {
            row.past_open_s = capacity.past_open_s.values().sum();
        }
    }

    fn read_plan(&mut self, date: NaiveDate, result: &CompactPlanningResult<'_>) {
        let with_hours: BTreeSet<_> = result
            .planned_order_loads()
            .iter()
            .map(|row| row.planned_order_id)
            .collect();
        let mut next = Last::default();
        let mut counts = BTreeMap::new();
        for row in result.planned_orders() {
            let (Some(start), Some(due)) = (row.mrp_start_date, row.mrp_due_date) else {
                continue;
            };
            let n = counts
                .entry((row.node, start, due, row.quantity))
                .or_insert(0);
            *n += 1;
            let key = (row.node.clone(), start, due, row.quantity, *n);
            if row.order_type == OrderType::Work && !with_hours.contains(&row.id) {
                next.late.insert(key.clone());
            }
            let lot = Lot {
                id: row.id,
                release_date: row.release_date,
                quantity: row.quantity,
            };
            next.lots.insert(key, lot);
        }
        if let Some(comparison) = &self.comparison {
            let begin = Instant::now();
            let real = std::mem::take(&mut self.real);
            let units = real.iter().map(|row| (row.id.clone(), row.quantity));
            next.real = units.collect();
            let plan = NextPlan {
                row: self.rows.len().saturating_sub(1),
                progress: progress(&self.last, &next, &self.known, date),
                rows: plan_rows(date, result, real, &mut self.names),
            };
            // A failed send means that the thread ended with a panic. The end of the trial
            // reports it.
            let _ = comparison.plans.send(plan);
            self.copy += begin.elapsed();
        }
        self.last = next;
        if let Some(row) = self.rows.last_mut() {
            row.planned_orders = result.planned_orders().len();
        }
    }

    // Jobs of late lots with the seconds that they still need.
    fn read_schedule(&mut self, input: &SchedulingSnapshot) {
        // Lots that became jobs after the plan are absent from its inputs.
        let mut seconds = 0;
        for order in &input.orders {
            let OrderRef::WorkOrder(id) = &order.order_ref else {
                continue;
            };
            if self.late_jobs.contains(&id.0) {
                for step in &order.operations {
                    let run = run_s(&order.durable_key, step, Decimal::ONE).unwrap_or(0);
                    seconds += step.base_setup_s + run;
                }
            }
        }
        if let Some(row) = self.rows.last_mut() {
            row.hidden_s = seconds;
        }
    }
}

// Finds what the factory did between two plans, only from the inputs of MRP.
fn progress(
    last: &Last,
    next: &Last,
    known: &BTreeMap<LotKey, String>,
    today: NaiveDate,
) -> Progress {
    let mut progress = Progress::default();
    // Only a loss lowers the units of a real order.
    let lost = |id: &String, before: Decimal| next.real.get(id).is_some_and(|now| *now < before);
    for (key, lot) in &last.lots {
        if let Some(real) = known.get(key) {
            if lost(real, lot.quantity) {
                progress.reduced.insert(real.clone());
            }
            progress.released.insert(planned(lot.id), real.clone());
        } else if lot.release_date < today && !next.lots.contains_key(key) {
            // The order ended before this plan, and has left the inputs.
            let gone = format!("gone {}", lot.id.0);
            progress.released.insert(planned(lot.id), gone);
        }
    }
    let reduced = last.real.iter().filter(|(id, units)| lost(id, **units));
    progress.reduced.extend(reduced.map(|(id, _)| id.clone()));
    let real = last.real.keys().chain(progress.released.values()).cloned();
    progress.finished = real.filter(|id| !next.real.contains_key(id)).collect();
    progress
}

fn plan_rows(
    date: NaiveDate,
    result: &CompactPlanningResult<'_>,
    real: Vec<OrderView>,
    names: &mut Names,
) -> PlanRows {
    let mut hours = BTreeMap::<PlannedOrderId, Hours>::new();
    for row in result.planned_order_loads() {
        let slot = (row.work_center_id.0.clone(), row.load_date);
        let hours = hours.entry(row.planned_order_id).or_default();
        *hours.entry(slot).or_default() += row.load_s;
    }
    let orders = result.planned_orders().map(|row| OrderView {
        source: row.item_source_id.0.clone(),
        quantity: row.quantity,
        release_date: row.release_date,
        receipt_date: row.receipt_date,
        due_at: row.receipt_date.into(),
        hours: hours.remove(&row.id).unwrap_or_default(),
        split_index: row.split_index,
        ..order(planned(row.id), names.place(row.node), row.order_type)
    });
    let orders = orders.collect();
    let needs = result.requirements().map(|row| NeedView {
        id: row.id.0.to_string(),
        place: names.place(row.node),
        need_date: row.need_date,
        user: match &*row.demand {
            DemandRef::PlannedWorkOrder(id) | DemandRef::PlannedTransferOrder(id) => {
                User::Order(planned(*id))
            }
            DemandRef::WorkOrderOperationLine(line) => {
                let job = line.0.split('/').next().unwrap_or_default();
                User::Order(job.to_owned())
            }
            DemandRef::TransferOrderLine(id) => User::Order(id.0.clone()),
            other => User::Sale(format!("{other:?}")),
        },
    });
    let needs: Vec<_> = needs.collect();
    let pegs = result.peggings().filter_map(|row| {
        let order = match &*row.supply {
            SupplyRef::Planned(id) => planned(*id),
            other => external_id(other)?.0.clone(),
        };
        Some(PegView {
            need: row.requirement_id.0.to_string(),
            order,
            quantity: row.pegged_qty,
        })
    });
    let pegs: Vec<_> = pegs.collect();
    let mut open_hours = Hours::new();
    for row in result
        .capacity_loads()
        .iter()
        .filter(|row| row.existing_s > 0)
    {
        open_hours.insert(
            (row.work_center_id.0.clone(), row.load_date),
            row.existing_s,
        );
    }
    PlanRows {
        date,
        orders: (orders, real),
        needs,
        pegs,
        open_hours,
    }
}

impl RunWatch for Watch {
    fn stage(&self, trial: TrialId, date: NaiveDate, stage: Stage<'_>) {
        let now = Instant::now();
        self.with(trial, |clock| {
            if let Some(row) = clock.rows.last_mut() {
                row.steps[clock.step] += now - clock.since;
            }
            let new_row = |clock: &mut Clock, has_plan| {
                clock.rows.push(Row {
                    date,
                    has_plan,
                    ..Row::default()
                });
            };
            clock.step = match stage {
                Stage::MrpInput => {
                    new_row(clock, true);
                    0
                }
                Stage::Mrp(input) => {
                    clock.read_input(input);
                    1
                }
                Stage::Plan(result) => {
                    clock.read_plan(date, result);
                    2
                }
                Stage::ScheduleInput => {
                    // A day with only a schedule has its own row.
                    if clock.rows.last().is_none_or(|row| row.date != date) {
                        new_row(clock, false);
                    }
                    3
                }
                Stage::Schedule(input) => {
                    clock.read_schedule(input);
                    4
                }
                Stage::Factory(result) => {
                    if let Some(row) = clock.rows.last_mut() {
                        row.operations = result.operations.len();
                    }
                    5
                }
            };
            clock.since = Instant::now();
        });
    }

    fn trial_done(&self, trial: TrialId) {
        let now = Instant::now();
        self.with(trial, |clock| {
            if let Some(row) = clock.rows.last_mut() {
                row.steps[clock.step] += now - clock.since;
            }
            if let Some(comparison) = clock.comparison.take() {
                let (changed, time) = comparison.finish();
                for (row, changed) in changed {
                    clock.rows[row].changed = changed;
                }
                clock.compare = time;
            }
        });
    }
}

fn seconds(time: Duration) -> f64 {
    time.as_secs_f64()
}

fn print_mean(name: &str, rows: &[&Row]) {
    if rows.is_empty() {
        return;
    }
    let count = f64::from(u32::try_from(rows.len()).unwrap_or(u32::MAX));
    let mut line = format!("{name:<24}{:>6}", rows.len());
    let mut total = 0.0;
    for step in 0..STEPS.len() {
        let time = seconds(rows.iter().map(|row| row.steps[step]).sum()) / count;
        total += time;
        line += &format!("{time:>10.3}");
    }
    let orders: usize = rows.iter().map(|row| row.planned_orders).sum();
    let operations: usize = rows.iter().map(|row| row.operations).sum();
    println!(
        "{line}{total:>10.3}{:>9}{:>9}",
        orders / rows.len(),
        operations / rows.len()
    );
}

/// Reads the highest resident memory of this process.
fn peak_memory() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM"))?;
    Some(
        line.split_whitespace()
            .skip(1)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Prints how much of the late lines was ready at the end of the need date.
fn print_ready(trial: usize, lines: &[&LineRow], ready: &BTreeMap<ExtKey, Decimal>) {
    let late = lines.iter().filter(|line| match line.results.get(trial) {
        Some(LineResult::Shipped { days_late }) => *days_late > 0,
        Some(LineResult::NotShipped { .. }) => true,
        None => false,
    });
    let late: Vec<_> = late.collect();
    let known = late.iter().filter_map(|line| {
        let units = ready.get(&line.sales_order_line_id)?;
        Some((*units, line.quantity))
    });
    let known: Vec<_> = known.collect();
    let count = |wanted: &dyn Fn(Decimal, Decimal) -> bool| {
        let rows = known.iter();
        rows.filter(|(units, all)| wanted(*units, *all)).count()
    };
    let percent =
        |least: i64| move |units, all| units * Decimal::ONE_HUNDRED >= Decimal::from(least) * all;
    println!(
        "    late lines at the end of the need date: {} of {} known, at least 95 percent ready {}, one unit missing {}, at least 50 percent ready {}, ready units {} of {}",
        known.len(),
        late.len(),
        count(&percent(95)),
        count(&|units, all| all - units == Decimal::ONE),
        count(&percent(50)),
        known.iter().map(|(units, _)| *units).sum::<Decimal>(),
        known.iter().map(|(_, all)| *all).sum::<Decimal>(),
    );
}

/// Prints the changed orders of one trial by their first reason.
fn print_changes(clock: &Clock) {
    let mut reasons = BTreeMap::<Reason, Changed>::new();
    let mut plans = 0;
    for row in &clock.rows {
        plans += usize::from(!row.changed.is_empty());
        for (reason, count) in &row.changed {
            let sum = reasons.entry(*reason).or_default();
            sum.quantities += count.quantities;
            sum.dates += count.dates;
        }
    }
    let part = |of: fn(&Changed) -> usize| {
        let rows = reasons.iter().map(|(reason, count)| (*reason, of(count)));
        let rows: BTreeMap<_, _> = rows.filter(|(_, count)| *count > 0).collect();
        (rows.values().sum::<usize>(), rows)
    };
    let (sum, rows) = part(|count| count.quantities);
    println!("    orders with other quantities: {sum}, first reasons {rows:?}");
    let (sum, rows) = part(|count| count.dates);
    println!("    orders with only other dates: {sum}, first reasons {rows:?}");
    let (sum, rows) = part(|count| count.quantities + count.dates);
    println!("    changes of planned orders: {sum} in {plans} plans, first reasons {rows:?}");
    println!(
        "    comparison of the plans: {:.1} s in the run, {:.1} s in a second thread",
        seconds(clock.copy),
        seconds(clock.compare),
    );
}

fn print_trial(number: usize, trial: &TrialValues) {
    let days = |average: Option<Decimal>, count: u32| {
        (average.unwrap_or_default() * Decimal::from(count)).round()
    };
    println!(
        "  trial {number}: due {}, on time {}, late {}, not shipped {}, days late {} + {} of open lines, stock {:.0}, setup {:.1} h, run {:.1} h, jobs without good units {:.0}, scrapped {:.0}, reduced orders {}",
        trial.lines_due,
        trial.lines_on_time,
        trial.lines_late,
        trial.lines_not_shipped,
        days(trial.average_days_late, trial.lines_late),
        days(trial.average_age_not_shipped, trial.lines_not_shipped),
        trial.stock_value_avg,
        trial.setup_hours,
        trial.run_hours,
        trial.loss_value,
        trial.scrapped_value.unwrap_or_default(),
        trial.reduced_orders.unwrap_or_default(),
    );
}

/// Prints the results of one policy. All values are of the counted days.
fn print_case(
    case: &CaseTrials,
    clocks: &[&Clock],
    lines: &[&LineRow],
    counted_from: NaiveDate,
    changes: bool,
) {
    println!("\n{}, {}", case.policy, case.condition);
    let trials = match &case.outcome {
        Ok(trials) => trials,
        Err(reason) => {
            println!("  failed: {reason}");
            return;
        }
    };
    for (index, (trial, clock)) in trials.iter().zip(clocks).enumerate() {
        print_trial(index + 1, trial);
        print_ready(index, lines, &clock.ready);
        // At the start of the run, and at the start of the counted days.
        for (name, from) in [("run", None), ("counted days", Some(counted_from))] {
            let rows = clock.rows.iter().filter(|row| Some(row.date) >= from);
            let rows: Vec<_> = rows.take(HIDDEN_DAYS).collect();
            let hours = |of: &dyn Fn(&Row) -> f64| {
                let days = rows.iter();
                let days = days.map(|row| format!("{:.0}", of(row) / HOUR_S));
                days.collect::<Vec<_>>().join(" ")
            };
            println!("    first {HIDDEN_DAYS} schedules of the {name}");
            println!(
                "      hours of released late lots without a booked day: {}",
                hours(&|row| row.hidden_s.to_f64().unwrap_or_default())
            );
            println!(
                "      open hours of booked days that are over: {}",
                hours(&|row| row.past_open_s.to_f64().unwrap_or_default())
            );
        }
        if changes {
            print_changes(clock);
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let text = std::fs::read_to_string(&cli.input).context("Could not read the settings")?;
    let mut input: serde_json::Value = serde_json::from_str(&text)?;
    let fields = input.as_object_mut();
    let fields = fields.ok_or_else(|| anyhow!("the settings must be an object"))?;
    // The counted days are the same for each number of extra days.
    fields.insert("max_extra_days".into(), 0.into());
    let settings = parse_settings(&input)?;
    let pool = PgPool::connect(&cli.database_url).await?;
    let begin = Instant::now();
    let settings = complete_settings(&pool, settings).await?;
    let data = start_data(&pool, &settings).await?;
    pool.close().await;
    println!("Start data   {:.1} s", begin.elapsed().as_secs_f64());
    println!("Peak memory  {}", peak_memory().unwrap_or_default());
    for warning in &data.warnings {
        println!("Warning: {warning}");
    }

    if let Some(path) = cli.check {
        return checked_trials(&data, &path);
    }
    let watch = Watch {
        count_changes: cli.changes,
        trials: Mutex::default(),
    };
    let begin = Instant::now();
    let result = runner::run(&data, &watch)?;
    let elapsed = begin.elapsed().as_secs_f64();
    let schedules = data.settings.replans().unwrap_or_default();
    println!("All trials   {elapsed:.1} s for {schedules} schedules");
    println!("Peak memory  {}", peak_memory().unwrap_or_default());

    let trials = watch
        .trials
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let counted_from = data.settings.counted_from();
    let counted_from = counted_from.context("the run has no counted days")?;
    for case in &result.cases {
        let clocks = trials.iter().filter(|(id, _)| id.case == case.case);
        let clocks: Vec<_> = clocks.map(|(_, clock)| clock).collect();
        let lines = result.charts.lines.iter();
        let lines = lines.filter(|line| of_case(line) == case.case.numbers());
        let lines: Vec<_> = lines.collect();
        print_case(case, &clocks, &lines, counted_from, cli.changes);
    }

    println!("\nMean seconds of each step");
    print!("{:<24}{:>6}", "", "days");
    for name in STEPS {
        print!("{name:>10}");
    }
    println!("{:>10}{:>9}{:>9}", "sum", "orders", "steps");
    for case in &result.cases {
        println!("{}, {}", case.policy, case.condition);
        let clocks = trials.iter().filter(|(id, _)| id.case == case.case);
        let rows: Vec<_> = clocks.flat_map(|(_, clock)| &clock.rows).collect();
        let (plans, alone): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.has_plan);
        print_mean("  plan and schedule", &plans);
        print_mean("  only a schedule", &alone);
    }
    if let Some(path) = cli.rows {
        write_rows(&path, &trials)?;
    }
    if let Some(path) = cli.lines {
        write_lines(&path, &result.charts.lines, &trials)?;
    }
    if result.cases.iter().any(|case| case.outcome.is_err()) {
        bail!("a policy failed");
    }
    Ok(())
}

/// The numbers of the policy and of the condition.
fn of_case(line: &LineRow) -> (u32, u32) {
    (line.policy_number, line.condition_number)
}

/// Writes the result of each sales line in each trial.
///
/// The ready units are empty for a line that was complete before the next plan, for a line
/// with releases and for a policy without a plan on the day after the need date.
fn write_lines(
    path: &std::path::Path,
    lines: &[LineRow],
    trials: &BTreeMap<TrialId, Clock>,
) -> Result<()> {
    let mut file = BufWriter::new(std::fs::File::create(path)?);
    writeln!(
        file,
        "policy,condition,trial,line,item,site,need_date,quantity,days_late,open_days,ready"
    )?;
    let clocks = trials
        .iter()
        .map(|(id, clock)| ((id.case.numbers(), id.trial), clock));
    let clocks: BTreeMap<_, _> = clocks.collect();
    for line in lines {
        for (trial, result) in (1..).zip(&line.results) {
            let (late, open) = match result {
                LineResult::Shipped { days_late } => (days_late.to_string(), String::new()),
                LineResult::NotShipped { open_days } => (String::new(), open_days.to_string()),
            };
            let clock = clocks.get(&(of_case(line), trial));
            let ready = clock.and_then(|clock| clock.ready.get(&line.sales_order_line_id));
            writeln!(
                file,
                "{},{},{trial},{},{},{},{},{},{late},{open},{}",
                line.policy_number,
                line.condition_number,
                line.sales_order_line_id.0,
                line.item_id.0,
                line.site_location_id.0,
                line.need_date,
                line.quantity,
                ready.map(ToString::to_string).unwrap_or_default(),
            )?;
        }
    }
    file.flush()?;
    Ok(())
}

fn write_rows(path: &std::path::Path, trials: &BTreeMap<TrialId, Clock>) -> Result<()> {
    let mut file = std::fs::File::create(path)?;
    writeln!(
        file,
        "policy,condition,trial,date,plan,mrp_input_s,mrp_s,read_s,schedule_input_s,schedule_s,factory_s,planned_orders,operations,hidden_h,past_open_h,changes,quantity_changes"
    )?;
    for (id, clock) in trials {
        for row in &clock.rows {
            let steps = row
                .steps
                .iter()
                .map(|time| format!("{:.4}", seconds(*time)));
            let hours = |seconds: Option<f64>| seconds.unwrap_or_default() / HOUR_S;
            let changed = |of: fn(&Changed) -> usize| row.changed.values().map(of).sum::<usize>();
            writeln!(
                file,
                "{},{},{},{},{},{},{},{},{:.1},{:.1},{},{}",
                id.case.policy + 1,
                id.case.condition + 1,
                id.trial,
                row.date,
                u8::from(row.has_plan),
                steps.collect::<Vec<_>>().join(","),
                row.planned_orders,
                row.operations,
                hours(row.hidden_s.to_f64()),
                hours(row.past_open_s.to_f64()),
                changed(|count| count.quantities + count.dates),
                changed(|count| count.quantities),
            )?;
        }
    }
    Ok(())
}

#[path = "../../sim-core/tests/common/checker/mod.rs"]
pub mod checker;

fn checked_trials(data: &sim_core::input::StartData, path: &std::path::Path) -> Result<()> {
    use sim_core::{
        engine::{RandomEvents, TrialPlan, simulate},
        ledger::Ledger,
        planner::PolicyPlanner,
        random::Trial,
        release::ReleaseRule,
        settings::{Events, VendorChoice},
        world::World,
    };
    let mut report = checker::Report::default();
    let settings = &data.settings;
    println!("Settings {settings:#?}");
    let charts = data.chart_plan()?;
    for start in &data.cases {
        if let Some(fault) = &start.fault {
            anyhow::bail!("{fault}")
        }
        let case = start.case;
        let policy = &settings.policies[case.policy];
        let inputs = data.inputs(start)?;
        let factory = data.factory_of(start);
        let release = ReleaseRule::new(policy, &inputs.snapshot);
        let dates: Vec<_> = settings.replan_dates(policy).collect();
        let schedules: Vec<_> = settings.schedule_dates(policy).collect();
        let events = settings.events_of(case.condition);
        for number in 1..=settings.trials {
            let watch = checker::Watch::default();
            {
                let mut a = watch.0.borrow_mut();
                a.names = factory.names.clone();
                a.quiet = events == Events::default();
                a.label = format!("run {:?} trial {number}", case.numbers());
            }
            let random = RandomEvents::new(
                Trial {
                    seed: settings.seed,
                    number,
                },
                &events,
            )?
            .with_vendors(&data.vendors);
            let world = World::new(inputs.opening.clone())?;
            let mut ledger = Ledger::recording(data.basis_of(start), &world, &charts)?;
            if policy.vendor_choice != VendorChoice::Stored {
                ledger.choose_vendors(&inputs.snapshot);
            }
            let mut observer = checker::Floor::new(ledger, watch.clone(), &world);
            observer.factory(factory, policy.material_scope);
            observer.random_parts = events.part_use_pct;
            let mut planner = PolicyPlanner::new(
                factory,
                &inputs,
                &start.horizons,
                settings.conditions[case.condition].known_days(),
                policy,
                watch.clone(),
            )?;
            let plan = TrialPlan {
                scope: policy.material_scope,
                release: &release,
                replan_dates: &dates,
                schedule_dates: &schedules,
                counted_from: settings.counted_from().context("missing start")?,
                end_date: settings.end_date().context("missing end")?,
                last_date: settings.last_date().context("missing last day")?,
                events: Some(&random),
                short_production: policy.effective_short_production(),
            };
            let result = simulate(
                &factory.factory(),
                &plan,
                world,
                &mut planner,
                &mut observer,
            );
            report.merge(std::mem::take(&mut watch.0.borrow_mut().report));
            std::fs::write(path, report.text())?;
            let ended = result?;
            let trial = observer.inner.finish(&ended.world, &factory.clock)?;
            println!("Case {:?}", case.numbers());
            print_trial(usize::try_from(number)?, &trial.values);
            for (date, t) in &watch.0.borrow().timings {
                println!("  {date} MRP checker {:.6} s", t.as_secs_f64());
            }
        }
    }
    Ok(())
}
