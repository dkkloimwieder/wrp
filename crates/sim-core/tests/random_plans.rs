//! Row 15 of the release order: random plants with all work as the schedule says.
//!
//! Check the next plan against the work that remains. The plants have two sites, transfers, stock,
//! safety stock, periods, lot limits, buffers, time fences and all settings of the release.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use mrp_core::{LotSizingRule, SafetyStockPolicy, SourceType};
use rust_decimal::Decimal;
use sim_core::fixture::follow::{Followed, follow};
use sim_core::fixture::plant::{PlantInputs, PlantSpec};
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
