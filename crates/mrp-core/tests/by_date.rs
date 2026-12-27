//! Plans of random plants from day to day.
#![expect(clippy::unwrap_used, reason = "the random plants are valid")]

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{ActionType, PlanningSnapshot, SupplyType, plan};
use rust_decimal::Decimal;

#[path = "by_date/free_hours.rs"]
mod free_hours;
#[path = "by_date/own_input.rs"]
mod own_input;
#[path = "by_date/plant.rs"]
mod plant;
#[path = "by_date/review.rs"]
mod review;
#[path = "by_date/rules.rs"]
mod rules;
#[path = "by_date/timing.rs"]
mod timing;
use plant::{Features, Random, plant, with_whole_units};

/// Adds purchases and jobs with their parts. No order is late.
fn with_orders(seed: u64, mut s: PlanningSnapshot) -> PlanningSnapshot {
    let mut g = Random(seed * 31 + 3);
    let mut b = SnapshotBuilder::default();
    for policy in s.policies.iter().filter(|p| !p.phantom) {
        let node = mrp_core::PoolNodeKey {
            item_id: policy.item_id.clone(),
            site_location_id: policy.site_location_id.clone(),
            demand_pool_id: s.common_pool_id.clone(),
        };
        if g.take(3) == 0 {
            b.po(&node, 1 + g.take(9), g.take(40));
        }
        let source = s
            .sources
            .iter()
            .find(|x| x.item_id == policy.item_id)
            .unwrap();
        let bom = s
            .boms
            .iter()
            .find(|bom| Some(&bom.id) == source.bom_revision_id.as_ref());
        if let Some(bom) = bom
            && node.site_location_id.0 == "site"
            && g.take(3) == 0
        {
            let start = g.take(20);
            let units = 1 + g.take(9);
            let job = b.work_order(&node, units, start, start + 3, Some(2));
            for line in &bom.components {
                let part = mrp_core::PoolNodeKey {
                    item_id: line.component_item_id.clone(),
                    ..node.clone()
                };
                b.work_order_input(&job, &part, units, start);
            }
        }
    }
    let extra = b.build();
    s.supplies = extra.supplies;
    for row in &mut s.supplies {
        row.durable_key = format!("order:{}", row.id.0);
        if row.supply_type == SupplyType::PurchaseOrderLine {
            row.id.0.insert_str(0, "open-");
        }
    }
    s.demands.extend(extra.demands);
    s
}

#[test]
fn plans_without_capacity_and_late_orders_keep_their_digest() {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut lots = 0;
    let (plants, expected) = if cfg!(debug_assertions) {
        (100, (11_702, 9_127_913_741_509_050_533))
    } else {
        (1000, (113_497, 13_260_208_715_430_830_772))
    };
    for seed in 0..plants {
        let sets = [
            "pslt", "psltv", "slty", "lz", "psltf", "sltrk", "pltvLk", "",
        ];
        let features = sets[usize::try_from(seed % 8).unwrap()];
        let mut s = with_orders(seed, plant(seed, Features(features)));
        s.capacity = None;
        let rows = s.supplies.iter();
        assert!(
            rows.clone()
                .all(|row| row.fixed_receipt_date >= Some(day(0)))
        );
        let result = plan(&s).unwrap();
        lots += result.planned_orders.len();
        for byte in serde_json::to_string(&result).unwrap().bytes() {
            digest = (digest ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    assert_eq!((lots, digest), expected);
}

/// Makes almost every part need and every purchase a fraction.
fn with_fractions(mut s: PlanningSnapshot) -> PlanningSnapshot {
    for line in s.boms.iter_mut().flat_map(|bom| &mut bom.components) {
        line.quantity_per_unit *= Decimal::new(137, 2);
        line.scrap_allowance_rate = Decimal::new(25, 3);
    }
    s
}

/// Counts the planned lots and the messages with another quantity, and reads all results.
fn plan_digest(plants: impl Iterator<Item = PlanningSnapshot>) -> (usize, usize, u64) {
    plants.fold((0, 0, 0xcbf2_9ce4_8422_2325), |(lots, less, digest), s| {
        let result = plan(&s).unwrap();
        let text = serde_json::to_string(&result).unwrap();
        let digest = text.bytes().fold(digest, |digest: u64, byte| {
            (digest ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        let messages = result.actions_by_type(ActionType::DecreaseQty).count();
        (lots + result.planned_orders.len(), less + messages, digest)
    })
}

// A debug build reads the first part of the plants.
const FRACTION_PLANTS: u64 = if cfg!(debug_assertions) { 40 } else { 200 };

#[test]
fn plans_with_fractions_keep_their_digest() {
    let plants = 0..FRACTION_PLANTS;
    let plants = plants.map(|seed| with_fractions(plant(seed, Features("psltvykr"))));
    let expected = if cfg!(debug_assertions) {
        (8_344, 0, 18_280_176_354_392_612_688)
    } else {
        (41_612, 0, 14_254_232_434_592_163_648)
    };
    assert_eq!(plan_digest(plants), expected);
}

#[test]
fn advice_with_fractions_keeps_its_digest() {
    let plants = (0..FRACTION_PLANTS).map(|seed| {
        let mut s = with_fractions(plant(seed, Features("psltvykr")));
        s = with_orders(seed, s);
        s.capacity = None;
        for job in &mut s.supplies {
            if job.supply_type == SupplyType::WorkOrder {
                job.start_qty = Some(job.remaining_qty * Decimal::new(107, 2));
            }
        }
        s
    });
    let expected = if cfg!(debug_assertions) {
        (7_808, 13, 1_006_472_124_241_053_798)
    } else {
        (38_833, 53, 17_741_634_965_724_651_387)
    };
    assert_eq!(plan_digest(plants), expected);
}

#[test]
fn whole_quantities_give_the_same_plan_with_and_without_whole_units() {
    let plants = if cfg!(debug_assertions) { 60 } else { 300 };
    for seed in 0..plants {
        let mut s = with_orders(seed, plant(seed, Features("psltvkr")));
        let without = serde_json::to_string(&plan(&s).unwrap()).unwrap();
        with_whole_units(&mut s);
        let with = serde_json::to_string(&plan(&s).unwrap()).unwrap();
        assert!(with == without, "seed {seed}");
    }
}

/// Names each quantity with a fraction in the JSON of a result.
fn fractions(name: &str, value: &serde_json::Value, found: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(fields) => {
            for (name, value) in fields {
                fractions(name, value, found);
            }
        }
        serde_json::Value::Array(rows) => {
            for row in rows {
                fractions(name, row, found);
            }
        }
        serde_json::Value::String(text) => {
            let quantity = name.ends_with("qty") || name.ends_with("quantity");
            if quantity && !text.parse::<Decimal>().unwrap().is_integer() {
                found.push(format!("{name} {text}"));
            }
        }
        _ => {}
    }
}

#[test]
fn each_quantity_of_a_plan_with_whole_units_is_whole() {
    let plants = if cfg!(debug_assertions) { 100 } else { 1000 };
    let mut reduced = 0;
    for seed in 0..plants {
        let mut s = with_fractions(plant(seed, Features("psltwykr")));
        if seed % 2 == 0 {
            s = with_orders(seed, s);
            for job in &mut s.supplies {
                if job.supply_type == SupplyType::WorkOrder {
                    job.start_qty = Some((job.remaining_qty * Decimal::new(107, 2)).ceil());
                }
            }
        }
        let result = plan(&s).unwrap();
        let mut found = Vec::new();
        fractions("", &serde_json::to_value(&result).unwrap(), &mut found);
        assert!(found.is_empty(), "seed {seed}: {found:?}");
        for order in &result.planned_orders {
            let source = s.sources.iter().find(|x| x.id == order.item_source_id);
            let good = order.start_qty * source.unwrap().yield_pct / Decimal::ONE_HUNDRED;
            assert_eq!(order.quantity, good.floor(), "seed {seed}");
            assert!(order.quantity >= Decimal::ONE, "seed {seed}");
        }
        reduced += result.actions_by_type(ActionType::DecreaseQty).count();
    }
    assert!(reduced > 0);
}

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

#[test]
fn with_free_hours_no_item_is_later_or_lower_than_without_capacity() {
    let plants = number("BY_DATE_PLANTS").unwrap_or(60);
    let mut worse = Vec::new();
    for features in ["pslt", "sltk", "psltr"] {
        for seed in 0..plants {
            for late_orders in [false, true] {
                worse.extend(free_hours::worse_items(seed, features, late_orders));
            }
        }
    }
    assert!(
        worse.is_empty(),
        "{} items:\n{}",
        worse.len(),
        worse.join("\n")
    );
}
