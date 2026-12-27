//! Rework jobs that use the item that they make. Their output never covers their own input.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    ActionType, CapacityInput, EnabledSupply, ExtKey, OpeningStock, PastOrder, Pegging,
    PlanHistory, PlanningResult, PlanningSnapshot, PoolNodeKey, Requirement, SupplyRef, SupplyType,
    plan, plan_compact,
};
use rust_decimal::Decimal;

use super::plant::{Features, Random, plant};
use super::with_orders;

/// Returns the need of a peg.
fn need<'a>(result: &'a PlanningResult, peg: &Pegging) -> &'a Requirement {
    let mut rows = result.requirements.iter();
    rows.find(|row| row.id == peg.requirement_id).unwrap()
}

/// Units that a job gives to its own input.
fn own_units(result: &PlanningResult) -> Decimal {
    let own = result.peggings.iter().filter(|peg| {
        let SupplyRef::External { supply_type, id } = &peg.supply else {
            return false;
        };
        *supply_type == SupplyType::WorkOrder
            && need(result, peg).enables_supply == Some(EnabledSupply::WorkOrder(id.clone()))
    });
    own.map(|peg| peg.pegged_qty).sum()
}

#[test]
fn the_input_of_a_rework_job_gets_a_supply_of_its_own() {
    // The job is overdue, comes today or comes later.
    for end in [-2, 0, 2] {
        for capacity in [None, Some(CapacityInput::default())] {
            let mut b = SnapshotBuilder::default();
            let x = b.item("X");
            b.buy(&x, 10);
            let job = b.work_order(&x, 5, -6, end, Some(1));
            b.work_order_input(&job, &x, 5, -6);
            b.sale(&x, 5, 3);
            let mut s = b.build();
            s.capacity = capacity;
            let result = plan(&s).unwrap();
            assert_eq!(own_units(&result), Decimal::ZERO, "end {end}");
            // The sale gets the units of the job, and the input gets a purchase.
            let bought: Decimal = result.planned_orders.iter().map(|row| row.quantity).sum();
            assert_eq!(bought, Decimal::from(5), "end {end}");
            let sold = result
                .peggings
                .iter()
                .find(|peg| peg.supply == job)
                .unwrap();
            assert_eq!(need(&result, sold).need_date, day(3));
            let cycles = result.actions_by_type(ActionType::DependencyCycle);
            assert_eq!(cycles.count(), 0, "end {end}");
        }
    }
}

/// Lets some jobs of a plant use their own item. Some of these jobs are overdue.
fn with_rework(seed: u64, mut s: PlanningSnapshot) -> PlanningSnapshot {
    let mut g = Random(seed * 53 + 11);
    let mut b = SnapshotBuilder::default();
    for row in &mut s.supplies {
        if row.supply_type != SupplyType::WorkOrder {
            continue;
        }
        if g.take(3) == 0 {
            row.fixed_receipt_date = Some(day(-1 - g.take(5)));
        }
        let job = SupplyRef::External {
            supply_type: row.supply_type,
            id: row.id.clone(),
        };
        let node: PoolNodeKey = row.node.clone();
        for _ in 0..g.take(3) {
            b.work_order_input(&job, &node, 1 + g.take(12), g.take(30) - 5);
        }
    }
    for mut row in b.build().demands {
        row.durable_key = format!("rework:{}", s.demands.len());
        row.demand = mrp_core::DemandRef::WorkOrderOperationLine(ExtKey(row.durable_key.clone()));
        s.demands.push(row);
    }
    s
}

/// Puts the first new lot of some items in stock before its day, as a simulation does.
fn with_early_goods(s: &mut PlanningSnapshot) {
    s.history = Some(PlanHistory::default());
    let result = plan_compact(s).unwrap();
    let mut history = PlanHistory::default();
    let mut nodes = BTreeSet::new();
    let mut stock = Vec::new();
    for lot in result.planned_orders() {
        let origin = result.lot_origin(lot.id).unwrap();
        if origin.plan_date <= s.snapshot_date || !nodes.insert(lot.node.clone()) {
            continue;
        }
        let id = ExtKey(format!("early {:?}", lot.id));
        history.orders.push(PastOrder {
            supply: SupplyRef::External {
                supply_type: SupplyType::PurchaseOrderLine,
                id,
            },
            node: lot.node.clone(),
            origin: origin.clone(),
            release_date: lot.release_date,
            open_parts: Vec::new(),
            early_units: lot.quantity,
            early_parts: Vec::new(),
        });
        stock.push(OpeningStock {
            node: lot.node.clone(),
            free_qty: lot.quantity,
            expiring: BTreeMap::new(),
            hard_inventory: BTreeMap::new(),
        });
    }
    for early in stock {
        match s
            .opening_stock
            .iter_mut()
            .find(|row| row.node == early.node)
        {
            Some(row) => row.free_qty += early.free_qty,
            None => s.opening_stock.push(early),
        }
    }
    s.history = Some(history);
}

#[test]
fn no_job_of_a_random_plant_covers_its_own_input() {
    let mut rework = 0;
    for seed in 0..160 {
        let sets = [
            "pslt", "psltv", "slty", "lz", "psltf", "sltrk", "pltvLk", "w",
        ];
        let features = Features(sets[usize::try_from(seed % 8).unwrap()]);
        let mut s = with_rework(seed, with_orders(seed, plant(seed, features)));
        for mode in ["hours", "early goods", "no hours"] {
            match mode {
                "early goods" => with_early_goods(&mut s),
                "no hours" => s.capacity = None,
                _ => {}
            }
            let result = plan(&s).unwrap();
            assert_eq!(own_units(&result), Decimal::ZERO, "seed {seed}, {mode}");
            rework += s
                .demands
                .iter()
                .filter(|row| row.durable_key.starts_with("rework"))
                .count();
        }
    }
    assert!(rework > 300, "{rework}");
}

#[test]
fn row_328_rework_jobs_cannot_close_a_circle() {
    for count in [2, 3] {
        let mut b = SnapshotBuilder::default();
        let x = b.item("X");
        b.buy(&x, 10);
        for _ in 0..count {
            let job = b.work_order(&x, 5, 0, 2, Some(1));
            b.work_order_input(&job, &x, 5, 0);
        }
        b.sale(&x, 5 * count, 3);
        let mut s = b.build();
        for capacity in [None, Some(CapacityInput::default())] {
            s.capacity = capacity;
            let result = plan(&s).unwrap();
            let bought: Decimal = result
                .peggings
                .iter()
                .filter(|peg| {
                    matches!(peg.supply, SupplyRef::Planned(_))
                        && need(&result, peg).need_date == day(0)
                })
                .map(|peg| peg.pegged_qty)
                .sum();
            assert_eq!(bought, Decimal::from(5), "one purchase starts the chain");
            let total: Decimal = result.planned_orders.iter().map(|lot| lot.quantity).sum();
            assert_eq!(total, Decimal::from(5 * count));
            s.demands.reverse();
            s.supplies.reverse();
            assert_eq!(result, plan(&s).unwrap());
            assert_eq!(
                result.actions_by_type(ActionType::DependencyCycle).count(),
                0
            );
        }
    }
}

#[test]
fn row_328_rework_can_use_an_earlier_jobs_output() {
    let mut b = SnapshotBuilder::default();
    let x = b.item("X");
    b.buy(&x, 10);
    b.free_stock(&x, 5);
    let a = b.work_order(&x, 5, 0, 2, Some(1));
    let second = b.work_order(&x, 5, 3, 5, Some(1));
    b.work_order_input(&a, &x, 5, 0);
    let input = b.work_order_input(&second, &x, 5, 3);
    let mut s = b.build();
    for capacity in [None, Some(CapacityInput::default())] {
        s.capacity = capacity;
        let result = plan(&s).unwrap();
        assert!(result.planned_orders.is_empty());
        assert!(result.peggings.iter().any(|peg| peg.supply == a
            && peg.pegged_qty == Decimal::from(5)
            && need(&result, peg).demand == input));
        s.demands.reverse();
        s.supplies.reverse();
        assert_eq!(result, plan(&s).unwrap());
    }
}
