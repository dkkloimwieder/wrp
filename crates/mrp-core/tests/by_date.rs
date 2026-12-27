//! Plans of random plants from day to day.
#![expect(clippy::unwrap_used, reason = "the random plants are valid")]

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{ActionType, PlanningSnapshot, SupplyType, plan};
use rust_decimal::Decimal;

#[path = "by_date/free_hours.rs"]
mod free_hours;
#[path = "by_date/moved.rs"]
mod moved;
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
#[path = "by_date/world.rs"]
mod world;
use plant::{Features, Random, plant, with_whole_units};
use world::{Case, Mode, Outcome};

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

// Includes the choice between joined and separate lots. A debug build reads the first tenth.
#[test]
fn plans_without_capacity_and_late_orders_keep_their_digest() {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut lots = 0;
    let (plants, expected) = if cfg!(debug_assertions) {
        (100, (24_634, 18_114_811_084_837_304_590))
    } else {
        (1000, (239_831, 8_991_824_614_536_055_809))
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

// Fractional parts with shared hours and no open orders.
#[test]
fn plans_with_fractions_keep_their_digest() {
    let plants = 0..FRACTION_PLANTS;
    let plants = plants.map(|seed| with_fractions(plant(seed, Features("psltvykr"))));
    let expected = if cfg!(debug_assertions) {
        (18_981, 0, 11_183_081_111_366_538_830)
    } else {
        (88_601, 0, 12_198_146_935_071_246_540)
    };
    assert_eq!(plan_digest(plants), expected);
}

// The jobs start more units than they finish, so the digest
// also covers the advice about open orders. Without capacity no need depends on hours.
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
        (14_824, 7, 4_472_380_504_006_448_315)
    } else {
        (82_353, 33, 446_940_144_363_052_916)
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

const DAILY: Case = Case {
    mode: Mode::Early,
    replan: 1,
    release: 7,
    horizon: None,
    capacity: true,
    history: true,
    days: 40,
};

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// Follows the plants with these features and prints one row of the table.
fn follow(features: &str, case: Case, plants: u64) -> Outcome {
    let first = number("BY_DATE_FIRST").unwrap_or(0);
    let plants = number("BY_DATE_PLANTS").unwrap_or(plants);
    let verbose = std::env::var("BY_DATE_VERBOSE").is_ok();
    let mut total = Outcome::default();
    let mut touched = 0;
    for seed in first..first + plants {
        let base = plant(seed, Features(features));
        let out = world::run(seed, &base, case, verbose);
        touched += u64::from(out.changed > 0);
        if verbose && let Some(first) = &out.first {
            eprintln!("{first}");
        }
        total.changed += out.changed;
        total.compared += out.compared;
        total.on_time += out.on_time;
        total.sales += out.sales;
        total.late_days += out.late_days;
        total.late_lots += out.late_lots;
        total.lots += out.lots;
        total.units += out.units;
        total.first = total.first.or(out.first);
    }
    eprintln!(
        "| {features} | {:?} {} {} {:?} {} | {touched} of {plants} | {} of {} | {} of {}, {} days | {} of {} | {} units |",
        case.mode,
        case.replan,
        case.release,
        case.horizon,
        case.capacity,
        total.changed,
        total.compared,
        total.on_time,
        total.sales,
        total.late_days,
        total.late_lots,
        total.lots,
        total.units
    );
    total
}

// With joins off, work ahead must leave every other lot alone. With joins on,
// each day can select a different plan. Check both the changes and the deliveries.
fn check_daily_plans(features: &str, expected: (usize, usize, i64)) {
    let separate = follow(&format!("{features}z"), DAILY, 6);
    assert_eq!(
        separate.changed,
        0,
        "{}",
        separate.first.unwrap_or_default()
    );
    let joined = follow(features, DAILY, 6);
    assert_eq!((joined.changed, joined.on_time, joined.late_days), expected);
}

#[test]
fn work_ahead_with_and_without_joins() {
    check_daily_plans("pslt", (1678, 33, 234));
}

#[test]
fn all_features_together_with_and_without_joins() {
    check_daily_plans("psltvLbfy", (1588, 29, 303));
}

#[test]
fn whole_units_with_and_without_joins() {
    check_daily_plans("psltvLbfyw", (1916, 31, 238));
}

#[test]
fn without_a_history_the_plants_order_nearly_the_same_units() {
    let planned = Case {
        mode: Mode::Plan,
        ..DAILY
    };
    let plain = Case {
        history: false,
        ..planned
    };
    // The parts of open orders can be late by hours, and MRP orders nothing twice for them.
    // Only the check of the safety stock can still plan a refill beside a late order.
    let hundred_thousand = Decimal::from(100_000);
    for (features, limit) in [("lt", 1), ("ltvLbfy", 1), ("pslt", 50)] {
        let expected = follow(features, planned, 20).units;
        let units = follow(features, plain, 20).units;
        let more = (units - expected) * hundred_thousand;
        assert!(more < expected * Decimal::from(limit), "{expected} {units}");
    }
}

#[test]
fn an_empty_history_does_not_change_the_first_plan() {
    for seed in 0..10 {
        let mut s = with_orders(seed, plant(seed, Features("psltvLbfykr")));
        let without = plan(&s).unwrap();
        s.history = Some(mrp_core::PlanHistory::default());
        assert_eq!(plan(&s).unwrap(), without, "seed {seed}");
    }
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

/// Prints the table of all features and ways to work.
///
/// BY_DATE_PLANTS=300 cargo test -p mrp-core --release --test by_date table -- --ignored --nocapture
#[test]
#[ignore = "follows many plants for the report"]
fn table() {
    let work = |mode| Case { mode, ..DAILY };
    let weekly = |mode| Case {
        replan: 7,
        ..work(mode)
    };
    let all = "psltvLbfy";
    let cases = [
        ("pslt", work(Mode::Plan)),
        ("pslt", work(Mode::Early)),
        ("pslt", work(Mode::Late)),
        ("pslt", work(Mode::Scrap)),
        ("psltvL", work(Mode::Plan)),
        ("psltvL", work(Mode::Early)),
        ("psltvLy", work(Mode::Early)),
        ("psltvLbf", work(Mode::Early)),
        ("psltk", work(Mode::Early)),
        (all, work(Mode::Plan)),
        (all, work(Mode::Early)),
        (all, work(Mode::Late)),
        ("pslt", weekly(Mode::Plan)),
        ("pslt", weekly(Mode::Early)),
        (all, weekly(Mode::Plan)),
        (all, weekly(Mode::Early)),
        ("psltz", work(Mode::Early)),
        ("psltvLbfykz", work(Mode::Early)),
        ("psltr", work(Mode::Early)),
        (
            "pslt",
            Case {
                horizon: Some(45),
                ..work(Mode::Early)
            },
        ),
        (
            "pslt",
            Case {
                capacity: false,
                ..work(Mode::Early)
            },
        ),
    ];
    eprintln!(
        "| Plants | Work, days between plans, release, horizon, capacity | Changed plants | Changed lots | Sales on time | Late lots |"
    );
    for (features, case) in cases {
        let out = follow(features, case, 20);
        if let Some(first) = out.first {
            eprintln!("{first}");
        }
    }
}

#[test]
#[ignore = "shows one plant"]
fn one() {
    let features = std::env::var("BY_DATE_FEATURES").unwrap_or_default();
    let case = Case {
        mode: if std::env::var("BY_DATE_AS_PLANNED").is_ok() {
            Mode::Plan
        } else {
            Mode::Early
        },
        capacity: std::env::var("BY_DATE_CAPACITY_OFF").is_err(),
        history: std::env::var("BY_DATE_PLAIN").is_err(),
        horizon: number("BY_DATE_HORIZON").map(|days| i32::try_from(days).unwrap()),
        ..DAILY
    };
    follow(&features, case, 1);
}
