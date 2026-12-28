//! Observations of a single trial. No decisions flow back to the planner.
use chrono::{Datelike, Duration, NaiveDate as Date};
use mrp_core::{
    CombineStart, DemandRef as Demand, ExtKey as Key, ItemPlanningPolicy as Policy,
    ItemSource as Source, LotSizingRule, PlannedOrder as Lot, PlanningMethod,
    PlanningSnapshot as Input, PoolNodeKey as Node, SupplyRef,
};
use rust_decimal::{Decimal as Q, RoundingStrategy};
use sim_core::{
    engine::Names,
    planner::{PlanWatch, Stage},
};
use std::{
    cell::RefCell,
    collections::{BTreeMap as Map, BTreeSet as Set},
    rc::Rc,
};
mod floor;
mod material;
mod paper;
pub use floor::{Floor, part_quantity};

#[derive(Default, Debug)]
/// Counts and up to twenty examples per rule across trials.
pub struct Report {
    pub counts: Map<&'static str, (usize, usize)>,
    pub info: Map<&'static str, usize>,
    pub examples: Vec<String>,
}
impl Report {
    /// Adds the evidence from another trial.
    pub fn merge(&mut self, other: Self) {
        for (k, v) in other.info {
            *self.info.entry(k).or_default() += v;
        }
        for line in other.examples {
            let rule = line.split_whitespace().next().unwrap_or_default();
            if self
                .examples
                .iter()
                .filter(|x| x.split_whitespace().next() == Some(rule))
                .count()
                < 20
            {
                self.examples.push(line)
            }
        }
        for (k, (n, v)) in other.counts {
            let a = self.counts.entry(k).or_default();
            a.0 += n;
            a.1 += v;
        }
    }
    /// Formats the counts and retained evidence.
    pub fn text(&self) -> String {
        let mut counts = self.counts.clone();
        for k in [
            "M0", "M1", "M2", "M3", "F1", "F2", "F3", "F4", "S1", "E1", "E2", "E3a", "E3b",
        ] {
            counts.entry(k).or_default();
        }
        format!(
            "rule (checked, violations) {:#?}\n{:#?}\n{}",
            counts,
            self.info,
            self.examples.join("\n")
        )
    }
}
#[derive(Default, Debug)]
/// Keeps a trial’s current plan and the comparisons with the previous one.
pub struct Audit {
    pub report: Report,
    pub label: String,
    pub quiet: bool,
    sales_changed: bool,
    pub timings: Vec<(Date, std::time::Duration)>,
    input_time: std::time::Duration,
    pub names: Names,
    pub date: Date,
    plan_date: Date,
    part_sources: Map<Key, usize>,
    part_boms: Map<Key, usize>,
    whole: Set<Key>,
    input: Option<Input>,
    schedule: Option<sched_core::SchedulingSnapshot>,
    pub rows: Map<Node, Vec<Row>>,
    history: material::History,
    paper: paper::Paper,
}
#[derive(Clone, Default, Debug)]
/// Shares one trial between the planner callbacks and the floor.
pub struct Watch(pub Rc<RefCell<Audit>>);
impl PlanWatch for Watch {
    fn stage(&self, date: Date, stage: Stage<'_>) {
        let mut a = self.0.borrow_mut();
        a.date = date;
        match stage {
            Stage::Mrp(s) => {
                let start = std::time::Instant::now();
                a.input = Some(s.clone());
                a.input_time = start.elapsed();
            }
            Stage::Plan(p) => {
                if let Some(s) = a.input.take() {
                    let start = std::time::Instant::now();
                    a.plan(
                        &s,
                        p.planned_orders().map(Lot::from),
                        p.requirements()
                            .map(|r| (r.node, r.need_date, r.required_qty)),
                    );
                    let elapsed = start.elapsed() + a.input_time;
                    a.timings.push((date, elapsed));
                    a.input = Some(s)
                }
            }
            Stage::Schedule(s) => a.schedule = Some(s.clone()),
            Stage::Factory(r) => {
                if let Some(s) = a.schedule.take() {
                    a.paper(&s, r)
                }
            }
            _ => (),
        }
    }
}
#[derive(Debug, Default, Clone)]
/// A date when stock, supply or demand changes.
pub struct Row {
    pub day: Date,
    pub opening: Q,
    pub open: Q,
    pub planned: Q,
    pub needs: [Q; 4],
    pub reserved: Q,
    pub expired: Q,
    pub closing: Q,
    pub safety: Q,
}
impl Audit {
    /// Records a promised shipping time in seconds from the trial start.
    pub fn scheduled_sale(&mut self, id: usize, t: i64) {
        self.paper.sales.insert(id, t);
    }
    fn note(&mut self, k: &'static str) {
        *self.report.info.entry(k).or_default() += 1;
    }
    fn check(&mut self, k: &'static str, n: &Node, d: Date, want: Q, got: Q) {
        let c = self.report.counts.entry(k).or_default();
        c.0 += 1;
        if want == got {
            return;
        }
        c.1 += 1;
        if c.1 > 20 {
            return;
        }
        let item = self.names.items.get(&n.item_id).unwrap_or(&n.item_id.0);
        let site = self
            .names
            .sites
            .get(&n.site_location_id)
            .unwrap_or(&n.site_location_id.0);
        let mut msg = format!(
            "{k} {} plan {} day {d} item {item} site {site} pool {} expected {want} actual {got}\nday opening orders lots sales forecast parts dispatch reserved expired closing safety",
            self.label, self.plan_date, n.demand_pool_id.0
        );
        for r in self.rows.get(n).into_iter().flatten() {
            let [s, f, p, t] = r.needs;
            msg += &format!(
                "\n{} {} {} {} {s} {f} {p} {t} {} {} {} {}",
                r.day, r.opening, r.open, r.planned, r.reserved, r.expired, r.closing, r.safety
            );
        }
        self.report.examples.push(msg);
    }
}
