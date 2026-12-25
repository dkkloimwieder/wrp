//! Measures the plans and schedules of a simulation without storing anything.
//!
//! `cargo run --release -p wamn-sim --example pilot -- --input settings.json --rows days.csv`
//!
//! The run has no extra days, so all results end with the counted days. For each policy,
//! the program prints the lines, the stock, the setup hours, the mean time of each plan
//! and each schedule, and the peak memory.
//!
//! `--changes` compares each plan with the one before it. It counts the planned orders
//! that changed, by the first reason. The comparison takes time between the steps, but the
//! measured times do not contain it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::NaiveDate;
use clap::Parser;
use mrp_core::{
    CompactPlanningResult, DemandRef, ExtKey, LotOrigin, OrderType, PlannedOrderId,
    PlanningSnapshot, PoolNodeKey, SupplyRef,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sched_core::{OrderRef, SchedulingSnapshot, run_s};
use sim_core::fixture::changes::{
    Hours, NeedView, OrderView, PegView, Place, PlanView, Progress, Reason, User, changes,
};
use sim_core::planner::Stage;
use sim_core::runner::{self, RunWatch, TrialId};
use sqlx::PgPool;
use wamn_sim::{complete_settings, parse_settings, start_data};

/// Days for which the report shows the released work that MRP does not see.
const HIDDEN_DAYS: usize = 14;
const HOUR_S: f64 = 3_600.0;

#[derive(Parser)]
struct Cli {
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    database_url: String,
    /// Settings of the run in JSON.
    #[arg(long)]
    input: PathBuf,
    /// File for one row of each plan and each schedule without a plan.
    #[arg(long)]
    rows: Option<PathBuf>,
    /// Count the planned orders that change between two plans.
    #[arg(long)]
    changes: bool,
}

/// Steps of a plan and a schedule, in the order of their columns.
const STEPS: [&str; 6] = ["MRP in", "MRP", "read", "sched in", "schedule", "factory"];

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
    changed: BTreeMap<Reason, usize>,
}

/// A lot in all plans: item, site and pool, first day and trigger of the group, number.
type LotKey = (PoolNodeKey, mrp_core::LotGroup, u32);

fn lot_key(node: &PoolNodeKey, origin: &LotOrigin) -> LotKey {
    (node.clone(), origin.group, origin.number)
}

/// The last plan of a trial.
#[derive(Default)]
struct Last {
    /// Planned lots by their key, with the release date.
    lots: BTreeMap<LotKey, (PlannedOrderId, NaiveDate)>,
    /// Lots without hours, although their route has rates.
    late: BTreeSet<LotKey>,
    view: Option<PlanView>,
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

fn place(node: &PoolNodeKey) -> Place {
    (node.item_id.0.clone(), node.site_location_id.0.clone())
}

fn planned(id: PlannedOrderId) -> String {
    format!("PLAN-{}", id.0)
}

/// An order without the values that the comparison of planned orders does not use.
fn order(id: String, node: &PoolNodeKey, order_type: OrderType) -> OrderView {
    OrderView {
        id,
        place: place(node),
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
        let supplies = input.supplies.iter();
        let real = supplies.map(|row| order(row.id.0.clone(), &row.node, OrderType::Work));
        self.real = real.collect();
        self.known.clear();
        for past in input.history.iter().flat_map(|history| &history.orders) {
            let key = lot_key(&past.node, &past.origin);
            if let Some(id) = external_id(&past.supply)
                && self.last.lots.contains_key(&key)
            {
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

    fn read_plan(&mut self, date: NaiveDate, result: &CompactPlanningResult<'_>, compare: bool) {
        let with_hours: BTreeSet<_> = result
            .planned_order_loads()
            .iter()
            .map(|row| row.planned_order_id)
            .collect();
        let mut next = Last::default();
        for row in result.planned_orders() {
            let Some(origin) = result.lot_origin(row.id) else {
                continue;
            };
            let key = lot_key(row.node, origin);
            if row.order_type == OrderType::Work && !with_hours.contains(&row.id) {
                next.late.insert(key.clone());
            }
            next.lots.insert(key, (row.id, row.release_date));
        }
        if compare {
            let after = view(date, result, std::mem::take(&mut self.real));
            if let (Some(before), Some(row)) = (&self.last.view, self.rows.last_mut()) {
                let progress = progress(&self.last, &next, &self.known, &after, before);
                let mut changed = BTreeMap::<Reason, BTreeSet<String>>::new();
                for change in changes(before, &after, &progress) {
                    // The view has no values of a real order, so only planned ones count.
                    if !change.order.ends_with("(released)") {
                        changed.entry(change.root).or_default().insert(change.order);
                    }
                }
                let count = changed.into_iter();
                row.changed = count
                    .map(|(reason, orders)| (reason, orders.len()))
                    .collect();
            }
            next.view = Some(after);
        }
        self.last = next;
        if let Some(row) = self.rows.last_mut() {
            row.planned_orders = result.planned_orders().len();
        }
    }

    // Jobs of late lots with the seconds that they still need.
    fn read_schedule(&mut self, input: &SchedulingSnapshot) {
        // Lots that became jobs after the plan are not in its history yet.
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
    after: &PlanView,
    before: &PlanView,
) -> Progress {
    let mut progress = Progress::default();
    for (key, (id, release)) in &last.lots {
        if let Some(real) = known.get(key) {
            progress.released.insert(planned(*id), real.clone());
        } else if !next.lots.contains_key(key) && *release < after.date {
            // The order ended before this plan, and its history ended too.
            let gone = format!("gone {}", id.0);
            progress.released.insert(planned(*id), gone);
        }
    }
    let open: BTreeSet<&str> = after.released.iter().map(|row| row.id.as_str()).collect();
    let real = before.released.iter().map(|row| row.id.clone());
    let real = real.chain(progress.released.values().cloned());
    progress.finished = real.filter(|id| !open.contains(id.as_str())).collect();
    progress
}

fn view(date: NaiveDate, result: &CompactPlanningResult<'_>, real: Vec<OrderView>) -> PlanView {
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
        ..order(planned(row.id), row.node, row.order_type)
    });
    let orders = orders.collect();
    let needs = result.requirements().map(|row| NeedView {
        id: row.id.0.to_string(),
        place: place(row.node),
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
    PlanView::new(date, (orders, real), &needs, &pegs, Vec::new(), open_hours)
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
                    clock.read_plan(date, result, self.count_changes);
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

/// Prints the results of one policy. All values are of the counted days.
fn print_case(
    case: &sim_core::result::CaseTrials,
    clocks: &[&Clock],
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
    let days = |average: Option<Decimal>, count: u32| {
        (average.unwrap_or_default() * Decimal::from(count)).round()
    };
    for (number, (trial, clock)) in (1..).zip(trials.iter().zip(clocks)) {
        println!(
            "  trial {number}: due {}, on time {}, late {}, not shipped {}, days late {} + {} of open lines, stock {:.0}, setup {:.1} h, run {:.1} h",
            trial.lines_due,
            trial.lines_on_time,
            trial.lines_late,
            trial.lines_not_shipped,
            days(trial.average_days_late, trial.lines_late),
            days(trial.average_age_not_shipped, trial.lines_not_shipped),
            trial.stock_value_avg,
            trial.setup_hours,
            trial.run_hours,
        );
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
            let mut reasons = BTreeMap::<Reason, usize>::new();
            let mut plans = 0;
            for row in &clock.rows {
                plans += usize::from(!row.changed.is_empty());
                for (reason, count) in &row.changed {
                    *reasons.entry(*reason).or_default() += count;
                }
            }
            let all: usize = reasons.values().sum();
            println!(
                "    changes of planned orders: {all} in {plans} plans, first reasons {reasons:?}"
            );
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
        print_case(case, &clocks, counted_from, cli.changes);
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
    if result.cases.iter().any(|case| case.outcome.is_err()) {
        bail!("a policy failed");
    }
    Ok(())
}

fn write_rows(path: &std::path::Path, trials: &BTreeMap<TrialId, Clock>) -> Result<()> {
    let mut file = std::fs::File::create(path)?;
    writeln!(
        file,
        "policy,condition,trial,date,plan,mrp_input_s,mrp_s,read_s,schedule_input_s,schedule_s,factory_s,planned_orders,operations,hidden_h,past_open_h,changes"
    )?;
    for (id, clock) in trials {
        for row in &clock.rows {
            let steps = row
                .steps
                .iter()
                .map(|time| format!("{:.4}", seconds(*time)));
            let hours = |seconds: Option<f64>| seconds.unwrap_or_default() / HOUR_S;
            writeln!(
                file,
                "{},{},{},{},{},{},{},{},{:.1},{:.1},{}",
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
                row.changed.values().sum::<usize>(),
            )?;
        }
    }
    Ok(())
}
