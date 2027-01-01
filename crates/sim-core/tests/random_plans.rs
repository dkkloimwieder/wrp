//! Row 15 of the release order: random plants with all work as the schedule says.
//!
//! Check the next plan against the work that remains. The plants have two sites, transfers, stock,
//! safety stock, periods, lot limits, buffers, time fences and all settings of the release.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};
use mrp_core::{
    DemandRef, LotSizingRule, OrderType, PlannedOrder, PlanningSnapshot, Requirement,
    SafetyStockPolicy, SourceType, SupplyRef, SupplyType, TriggerType,
};
use rust_decimal::Decimal;
use sim_core::fixture::changes::{Day, OrderView};
use sim_core::fixture::follow::{Followed, follow};
use sim_core::fixture::plant::{PlantInputs, PlantSpec, case_a, case_b, case_c, case_d};
use sim_core::ids::JobId;
use sim_core::random::Generator;
use sim_core::settings::{CombineDays, ReleasedWorkDates};

struct Choices(Generator);

impl Choices {
    fn below(&mut self, limit: u32) -> u32 {
        u32::try_from(self.0.next_u64() % u64::from(limit)).unwrap()
    }

    fn one_in(&mut self, limit: u32) -> bool {
        self.below(limit) == 0
    }
}

const DAYS: u32 = 45;
/// Hours of one lot. Every rate then is a short decimal number.
const HOURS: [u32; 4] = [1, 2, 4, 8];

/// A random plant with its settings.
fn plant(seed: u64) -> (PlantSpec, PlantInputs) {
    let mut c = Choices(Generator::new(seed));
    let mut plant = PlantSpec::new("random", DAYS);
    if c.one_in(2) {
        plant.workday_mask = 0b001_1111;
    }
    plant.combine_days = [0, 1, 7, 14][c.below(4) as usize];
    plant.sites.push("east".to_owned());
    let stations = ["m1", "m2", "m3"];
    for name in stations {
        plant.station(name, "main");
    }
    plant.station("e1", "east");
    plant.buy("steel", "main", 1 + c.below(8));
    plant.buy("wire", "main", 1 + c.below(5));
    plant.buy("steel", "east", 1 + c.below(6));
    let mut parts = vec!["steel", "wire"];
    // Each item can use the ones before it.
    for (index, item) in ["shaft", "motor", "frame", "pump", "gate"]
        .into_iter()
        .enumerate()
    {
        let lot = [1, 2, 4][c.below(3) as usize];
        let count = 1 + c.below(2);
        let steps: Vec<_> = (0..count)
            .map(|_| (stations[c.below(3) as usize], HOURS[c.below(4) as usize]))
            .collect();
        let mut lines = Vec::new();
        for part in &parts {
            if c.one_in(2) || (lines.is_empty() && *part == "wire") {
                lines.push((*part, 1 + c.below(2), c.below(count) as usize));
            }
        }
        if index == 1 && c.one_in(2) {
            // The motor comes from the other site.
            let steps = [("e1", HOURS[c.below(4) as usize])];
            plant.make(item, "east", lot, &steps, &[("steel", 1, 0)]);
            plant.transfer(item, "main", "east", c.below(4));
        } else {
            plant.make(item, "main", lot, &steps, &lines);
        }
        parts.push(item);
    }
    for good in &mut plant.goods {
        if c.one_in(4) {
            good.stock = c.below(8);
        }
    }
    for item in ["pump", "gate", "frame"] {
        for _ in 0..1 + c.below(4) {
            plant.sale(item, 1 + c.below(8), 12 + c.below(DAYS - 14));
        }
    }
    let mut inputs = plant.inputs().unwrap();
    let policy = &mut inputs.settings.policies[0];
    policy.replan_days = [1, 1, 3, 7][c.below(4) as usize];
    policy.schedule_days = Some(1 + c.below(policy.replan_days));
    policy.release_days = Some([7, 14][c.below(2) as usize]);
    policy.released_work_dates = Some(match c.below(4) {
        0 => ReleasedWorkDates::Schedule,
        _ => ReleasedWorkDates::Planned,
    });
    policy.combine_days = Some(CombineDays::Days(plant.combine_days));
    let snapshot = &mut inputs.inputs.snapshot;
    if c.one_in(3) {
        snapshot.capacity.as_mut().unwrap().capacity_buffer_days = 1 + c.below(2);
    }
    for row in &mut snapshot.policies {
        if c.one_in(6) {
            row.safety_stock_qty = Decimal::from(1 + c.below(5));
            row.safety_stock_policy =
                [SafetyStockPolicy::Soft, SafetyStockPolicy::Hard][c.below(2) as usize];
        }
        if c.one_in(6) {
            row.lot_sizing_rule = LotSizingRule::Poq;
            row.period_order_days = Some(2 + c.below(8));
        }
        if c.one_in(8) {
            row.planning_time_fence_days = 1 + c.below(4);
        }
        if c.one_in(6) {
            row.gr_processing_days = c.below(3);
            let node = mrp_core::NodeKey {
                item_id: row.item_id.clone(),
                site_location_id: row.site_location_id.clone(),
            };
            let days = &mut inputs.factory.processing_days;
            days.insert(node, row.gr_processing_days);
        }
    }
    for source in &mut snapshot.sources {
        if source.source_type == SourceType::Buy && c.one_in(3) {
            source.max_order_qty = Some(Decimal::from(3 + c.below(10)));
        }
        if source.source_type == SourceType::Buy && c.one_in(3) {
            source.min_order_qty = Decimal::from(2 + c.below(8));
            if source
                .max_order_qty
                .is_some_and(|most| most < source.min_order_qty)
            {
                source.max_order_qty = None;
            }
        }
    }
    (plant, inputs)
}

fn run(seed: u64) -> (PlantInputs, Followed) {
    let (plant, inputs) = plant(seed);
    let run = follow(&inputs, &plant.sale_names()).unwrap();
    (inputs, run)
}

/// Only orders released from a schedule are firm. A preview can regroup.
#[test]
fn row_15_random_plants_keep_released_orders() {
    let mut compared = [0; 2];
    for seed in 0..30 {
        let (inputs, run) = run(seed);
        let planned =
            inputs.settings.policies[0].released_work_dates == Some(ReleasedWorkDates::Planned);
        for [before, after] in run.days.array_windows() {
            for old in before.view.planned.iter().chain(&before.view.released) {
                let id = after.progress.released.get(&old.id).unwrap_or(&old.id);
                if id == &old.id && old.split_index != 0 || after.progress.finished.contains(id) {
                    continue;
                }
                let new = after
                    .view
                    .released
                    .iter()
                    .find(|row| row.id == *id)
                    .unwrap();
                assert_eq!(
                    (&old.place, old.quantity, &old.source),
                    (&new.place, new.quantity, &new.source),
                    "seed {seed} {}",
                    after.view.date
                );
                if planned && old.id == *id {
                    assert_eq!(
                        (old.release_date, old.receipt_date),
                        (new.release_date, new.receipt_date),
                        "seed {seed} {}",
                        after.view.date
                    );
                }
                compared[usize::from(planned)] += 1;
            }
        }
    }
    assert!(compared.iter().all(|n| *n > 0));
}

#[derive(Default, Debug)]
struct Links {
    // Planned and released jobs, planned and real transfers, sales.
    users: [usize; 5],
    forecast: usize,
    refills: usize,
    past: usize,
    fenced: usize,
    later_source: usize,
    unexplained: usize,
}

impl Links {
    fn check(&mut self, name: &str, s: &PlanningSnapshot, part: &PlannedOrder, need: &Requirement) {
        if part.trigger_type == TriggerType::SafetyStockRefill {
            self.refills += 1;
        }
        if part.trigger_type != TriggerType::MrpShortage {
            return;
        }
        let user = match need.demand {
            DemandRef::PlannedWorkOrder(_) => 0,
            DemandRef::WorkOrderOperationLine(_) => 1,
            DemandRef::PlannedTransferOrder(_) => 2,
            DemandRef::TransferOrderLine(_) => 3,
            DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_) => 4,
            DemandRef::Forecast(_) => {
                self.forecast += 1;
                return;
            }
            DemandRef::FirmPlannedOrderLine(_) => unreachable!("no firm orders in these plants"),
        };
        self.users[user] += 1;
        if part.available_date <= need.need_date {
            return;
        }
        let policy = s
            .policies
            .iter()
            .find(|p| {
                p.item_id == part.node.item_id && p.site_location_id == part.node.site_location_id
            })
            .unwrap();
        if part.required_release_date < s.snapshot_date {
            self.past += 1;
        } else if part.required_release_date
            < s.snapshot_date + Days::new(policy.planning_time_fence_days.into())
        {
            self.fenced += 1;
        } else if s
            .sources
            .iter()
            .filter(|src| {
                src.item_id == part.node.item_id
                    && src.site_location_id == part.node.site_location_id
            })
            .all(|src| src.effective_date > Some(need.need_date))
        {
            self.later_source += 1;
        } else {
            self.unexplained += 1;
            eprintln!("{name} {} {need:?} {part:?}", s.snapshot_date);
        }
    }
}

#[derive(Default, Debug)]
struct Counts {
    plans: usize,
    capacity: usize,
    followed: usize,
    late: usize,
    earlier: usize,
    different: usize,
    other: usize,
    unmatched: usize,
    unmatched_jobs: usize,
    unmatched_purchases: usize,
}

// A planned job can only be traced by its work and the sales it fills.
// Refuse ties on either side. Once released, only its real number counts.
fn trace(job: &OrderView, days: &[Day]) -> Option<String> {
    let mut id = job.id.clone();
    let same = |row: &&OrderView| {
        row.place == job.place
            && row.source == job.source
            && row.quantity == job.quantity
            && !job.needs.is_empty()
            && row.needs == job.needs
    };
    for [before, after] in days.array_windows() {
        if id.starts_with("WO-") {
            break;
        }
        if let Some(real) = after.progress.released.get(&id) {
            return Some(real.clone());
        }
        let remaining = before
            .view
            .planned
            .iter()
            .filter(same)
            .filter(|row| !after.progress.released.contains_key(&row.id));
        let mut next = after.view.planned.iter().filter(same);
        id = next.next()?.id.clone();
        if next.next().is_some() || remaining.count() != 1 {
            return None;
        }
    }
    Some(id)
}

type Jobs<'a> = BTreeMap<&'a str, (&'a OrderView, NaiveDate)>;

fn observe(name: &str, run: &Followed, links: &mut [Links; 2], counts: &mut Counts) {
    let mut tracked = BTreeMap::new();
    for (i, s) in run.inputs.iter().enumerate() {
        counts.plans += 1;
        counts.capacity += usize::from(s.capacity.is_some());
        let view = &run.days[i].view;
        let progress = run
            .days
            .get(i + 1)
            .map_or(&run.last_progress, |d| &d.progress);
        let rows: BTreeMap<_, _> = view
            .planned
            .iter()
            .chain(&view.released)
            .map(|row| (row.id.as_str(), row))
            .collect();
        let result = mrp_core::plan(s).unwrap();
        let orders: BTreeMap<_, _> = result.planned_orders.iter().map(|o| (o.id, o)).collect();
        let needs: BTreeMap<_, _> = result.requirements.iter().map(|r| (r.id, r)).collect();
        let mut placed = BTreeMap::<_, Jobs>::new();
        let mut late = BTreeMap::<_, Jobs>::new();
        for peg in &result.peggings {
            let need = needs[&peg.requirement_id];
            let (po, jobs) = match &peg.supply {
                SupplyRef::Planned(id) => {
                    let part = orders[id];
                    if part.order_type == OrderType::Work {
                        continue;
                    }
                    links[usize::from(part.order_type == OrderType::Transfer)]
                        .check(name, s, part, need);
                    let plan = format!("PLAN-{}", id.0);
                    if part.order_type != OrderType::Purchase
                        || !progress.released.contains_key(&plan)
                    {
                        continue;
                    }
                    (plan, &mut placed)
                }
                SupplyRef::External {
                    supply_type: SupplyType::PurchaseOrderLine,
                    id,
                } => {
                    let po = format!("PO-{}", id.0);
                    // Arrived purchases can still appear as goods in processing.
                    if rows
                        .get(po.as_str())
                        .is_none_or(|row| row.receipt_date <= need.need_date)
                    {
                        continue;
                    }
                    (po, &mut late)
                }
                _ => continue,
            };
            let job = match &need.demand {
                DemandRef::PlannedWorkOrder(id) => format!("PLAN-{}", id.0),
                DemandRef::WorkOrderOperationLine(line) => {
                    format!("WO-{}", JobId::from_line_key(line).unwrap().0)
                }
                _ => continue,
            };
            // With capacity, the finished plan dates job parts at the job start.
            let row = rows[job.as_str()];
            jobs.entry(po)
                .or_default()
                .insert(&row.id, (row, need.need_date));
        }
        // Keep all original users of a qualifying purchase. It might already
        // be late for one of them and on time for another.
        for (plan, real) in &progress.released {
            if !real.starts_with("PO-") {
                continue;
            }
            let Some(order) = rows.get(plan.as_str()) else {
                counts.unmatched_purchases += 1;
                continue;
            };
            if let Some(jobs) = placed.remove(plan)
                && jobs.values().any(|(_, start)| order.receipt_date <= *start)
            {
                counts.followed += 1;
                tracked.insert(real, (i, order.receipt_date, jobs));
            }
        }
        for (po, jobs) in late {
            if let Some((first, arrival, old)) = tracked.remove(&po) {
                counts.classify(&run.days[first..=i], arrival, old, jobs);
            }
        }
    }
}

impl Counts {
    fn classify(&mut self, days: &[Day], arrival: NaiveDate, old: Jobs<'_>, jobs: Jobs<'_>) {
        self.late += 1;
        let traced: Vec<_> = old
            .values()
            .map(|(job, start)| (trace(job, days), &job.place, *start))
            .collect();
        let mut earlier = false;
        let mut different = false;
        let mut other = false;
        for (id, (job, start)) in jobs {
            if let Some((_, _, before)) = traced.iter().find(|(key, ..)| key.as_deref() == Some(id))
            {
                earlier |= arrival <= *before && start < *before;
                other = true;
            } else if traced
                .iter()
                .all(|(key, place, _)| key.is_some() || *place != &job.place)
            {
                different = true;
            } else {
                self.unmatched_jobs += 1;
            }
        }
        // Count each purchase once, even if several jobs are late together.
        if earlier {
            self.earlier += 1;
        } else if different {
            self.different += 1;
        } else if other {
            self.other += 1;
        } else {
            self.unmatched += 1;
        }
    }
}

#[test]
fn bought_and_transferred_parts_over_time() {
    for early in [0, 3] {
        let mut links = [Links::default(), Links::default()];
        let mut random = Counts::default();
        let mut cases = Counts::default();
        let plants =
            (0..30)
                .map(plant)
                .chain(
                    [case_a(), case_b(), case_c(), case_d()]
                        .into_iter()
                        .map(|p| {
                            let inputs = p.inputs().unwrap();
                            (p, inputs)
                        }),
                );
        for (i, (plant, mut inputs)) in plants.enumerate() {
            let snapshot = &mut inputs.inputs.snapshot;
            for row in &mut snapshot.policies {
                if snapshot.sources.iter().any(|src| {
                    src.source_type == SourceType::Buy
                        && src.item_id == row.item_id
                        && src.site_location_id == row.site_location_id
                }) {
                    row.order_early_days = early;
                }
            }
            let run = follow(&inputs, &plant.sale_names()).unwrap();
            let counts = if i < 30 { &mut random } else { &mut cases };
            observe(&format!("{}-{i}", plant.name), &run, &mut links, counts);
        }
        eprintln!("{early} days random {random:?} cases {cases:?}");
        for (label, link) in ["bought", "transferred"].into_iter().zip(links) {
            let checked = link.users.iter().sum::<usize>();
            eprintln!("{label} {checked} {link:?}");
            assert!(checked > 0);
            assert_eq!(link.unexplained, 0);
        }
    }
}
