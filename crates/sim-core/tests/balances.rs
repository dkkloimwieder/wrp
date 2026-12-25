//! Random events of the factory keep every balance.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::{OrderType, PlannedOrderId, PoolNodeKey};
use proptest::test_runner::{Config, TestCaseError};
use proptest::{collection::vec, prelude::any, prop_assert, prop_assert_eq, proptest};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{ExtKey, SchedTime, Trip};
use sim_core::SimError;
use sim_core::assign::{NewPlan, PlannedLot};
use sim_core::fixture::{date, lot, midnight, need, node, part, peg, purchase, run, sale};
use sim_core::ids::{NeedKey, PegSupply, SaleId, SupplyKey, WorkRef};
use sim_core::stock::Flows;
use sim_core::world::{Opening, OperationStatus, QueuedOperation, World};

const NODES: usize = 4;

fn place(index: usize) -> PoolNodeKey {
    let site = if index.is_multiple_of(2) {
        "EAST"
    } else {
        "WEST"
    };
    node(["P", "Q"][index / 2], site)
}

/// Quantities have six decimal places, as in the database.
fn units(millionths: u64) -> Decimal {
    Decimal::from_i128_with_scale(millionths.into(), 6)
}

/// SplitMix64, so one number describes a whole plan.
struct Choices(u64);

impl Choices {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(limit).unwrap()).unwrap()
    }

    fn quantity(&mut self) -> Decimal {
        units(1 + self.next() % 5_000_000)
    }

    /// A part of a quantity, often all of it.
    fn portion(&mut self, of: Decimal) -> Decimal {
        match self.below(3) {
            0 => (of * units(self.next() % 1_000_000)).trunc_with_scale(6),
            _ => of,
        }
    }

    fn shuffle<T>(&mut self, rows: &mut [T]) {
        for last in (1..rows.len()).rev() {
            rows.swap(last, self.below(last + 1));
        }
    }

    fn pick<T: Copy>(&mut self, rows: &[T]) -> Option<T> {
        (!rows.is_empty()).then(|| rows[self.below(rows.len())])
    }
}

/// Assigns the real state at random: open needs, new lots, stock and coming orders.
fn random_plan(world: &World, choices: &mut Choices) -> NewPlan {
    let mut wanted = Vec::new();
    for (index, sale) in world.sales().iter().enumerate() {
        if sale.shipped_at.is_none() {
            wanted.push((
                NeedKey::Sale(SaleId(index), 0),
                sale.order.node.clone(),
                sale.order.quantity,
            ));
        }
    }
    for (id, job) in world.jobs() {
        for (index, line) in job.lines.iter().enumerate().filter(|(_, line)| !line.taken) {
            wanted.push((
                NeedKey::JobLine(*id, index),
                PoolNodeKey::clone(&line.node),
                line.needed,
            ));
        }
    }
    for (id, row) in world.ordered() {
        let origin = PoolNodeKey {
            site_location_id: row.origin_site_location_id.clone(),
            ..PoolNodeKey::clone(&row.node)
        };
        wanted.push((NeedKey::Transfer(*id, 0), origin, row.quantity));
    }
    let mut ranks: Vec<u64> = (1..=60).collect();
    choices.shuffle(&mut ranks);
    let mut rank = move || ranks.pop().unwrap();
    let mut plan = NewPlan::default();
    for id in 1..=u64::try_from(choices.below(6)).unwrap() {
        let order_type =
            [OrderType::Purchase, OrderType::Work, OrderType::Transfer][choices.below(3)];
        let target = choices.below(NODES);
        let mut row = lot(id, order_type, &place(target), choices.quantity());
        match order_type {
            OrderType::Purchase => {}
            OrderType::Transfer => {
                // The other site has the same item.
                let origin = target ^ 1;
                let key = |item| NeedKey::PlannedTransfer(row.id, item);
                plan.needs
                    .push(need(key(0), rank(), &place(origin), row.quantity));
                if choices.below(3) == 0 {
                    // Some transfers also need the other item of the site.
                    let more = choices.quantity();
                    plan.needs
                        .push(need(key(1), rank(), &place(origin ^ 2), more));
                }
            }
            OrderType::Work => {
                row.operations = 1 + choices.below(2);
                for _ in 0..choices.below(4) {
                    let operation = choices.below(row.operations);
                    let from = place(choices.below(NODES));
                    plan.needs
                        .push(part(&mut row, rank(), operation, &from, choices.quantity()));
                }
            }
        }
        plan.lots.push(row);
    }
    for (key, node, quantity) in wanted {
        plan.needs.push(need(key, rank(), &node, quantity));
    }

    let mut supplies = Vec::new();
    for (node, balance) in world.stock().iter() {
        supplies.push((PegSupply::Stock, node.clone(), balance.usable()));
    }
    let mut coming = |key, node: &PoolNodeKey, quantity| {
        supplies.push((PegSupply::Order(key), node.clone(), quantity));
    };
    for row in &plan.lots {
        coming(SupplyKey::Planned(row.id), &row.node, row.quantity);
    }
    for (id, row) in world.purchases() {
        coming(SupplyKey::Purchase(*id), &row.node, row.quantity);
    }
    for (id, row) in world.ordered() {
        coming(SupplyKey::Transfer(*id), &row.node, row.quantity);
    }
    for (id, row) in world.transfers() {
        coming(SupplyKey::Transfer(*id), &row.node, row.quantity);
    }
    for (id, row) in world.jobs() {
        coming(SupplyKey::Job(*id), &row.node, row.quantity);
    }
    for (key, row) in world.processing() {
        coming(*key, &row.node, row.quantity);
    }
    choices.shuffle(&mut supplies);
    for row in &plan.needs {
        let mut open = row.quantity;
        for (supply, node, rest) in &mut supplies {
            if *node == *row.node {
                let given = choices.portion(open.min(*rest));
                if given > Decimal::ZERO {
                    // MRP can give units of one supply in two passes.
                    let first = (given / units(3_000_000)).trunc_with_scale(6);
                    for quantity in [first, given - first] {
                        if quantity > Decimal::ZERO {
                            plan.pegs.push(peg(row.key, *supply, quantity));
                        }
                    }
                    open -= given;
                    *rest -= given;
                }
            }
        }
    }
    plan
}

fn shuffled(plan: &NewPlan, choices: &mut Choices) -> NewPlan {
    let mut plan = plan.clone();
    choices.shuffle(&mut plan.lots);
    choices.shuffle(&mut plan.needs);
    choices.shuffle(&mut plan.pegs);
    for lot in &mut plan.lots {
        choices.shuffle(&mut lot.lines);
    }
    plan
}

/// The movements that the test expects, counted apart from the factory.
#[derive(Default)]
struct Expected {
    flows: BTreeMap<PoolNodeKey, Flows>,
    /// Units and value outside the usable stock.
    away: Decimal,
}

impl Expected {
    fn at(&mut self, node: &PoolNodeKey) -> &mut Flows {
        self.flows.entry(node.clone()).or_default()
    }

    fn check(&self, world: &World) -> Result<(), TestCaseError> {
        let mut away = Decimal::ZERO;
        for index in 0..NODES {
            let node = place(index);
            let flows = self.flows.get(&node).copied().unwrap_or_default();
            let balance = world.stock().balance(&node);
            prop_assert_eq!(flows, *balance.flows());
            let closing = flows.opening + flows.released - flows.used - flows.shipped - flows.sent;
            prop_assert_eq!(closing, balance.usable());
            prop_assert!(balance.usable() >= Decimal::ZERO && balance.free() >= Decimal::ZERO);
            prop_assert!(balance.reserved() >= Decimal::ZERO);
            away += balance.processing();
        }
        away += world
            .transfers()
            .values()
            .map(|t| t.quantity)
            .sum::<Decimal>();
        prop_assert_eq!(away, self.away);
        Ok(())
    }
}

fn reserved(world: &World) -> BTreeMap<NeedKey, Decimal> {
    let needs = world.assignments().needs();
    needs.map(|(key, need)| (key, need.reserved())).collect()
}

// Each unit is worth 2, so values follow quantities.
fn value(_: &PoolNodeKey, quantity: Decimal) -> Result<Decimal, SimError> {
    Ok(quantity * Decimal::TWO)
}

fn queue(world: &mut World) {
    let entries = |work, count: usize| {
        (0..count).map(move |operation| QueuedOperation {
            work,
            operation,
            start_at: SchedTime(0),
            end_at: SchedTime(10),
        })
    };
    let mut rows = Vec::new();
    for (id, job) in world.jobs() {
        let open = |entry: &QueuedOperation| {
            job.operations[entry.operation].status == OperationStatus::Waiting
        };
        rows.extend(entries(WorkRef::Job(*id), job.operations.len()).filter(open));
    }
    for (id, lot) in world.lots() {
        rows.extend(entries(WorkRef::Planned(*id), lot.operations));
    }
    let station = BTreeMap::from([(ExtKey("M1".into()), rows)]);
    world.set_queues(station, Vec::new());
}

fn step(
    world: &mut World,
    expected: &mut Expected,
    choices: &mut Choices,
) -> Result<(), TestCaseError> {
    let lots_of = |world: &World, order_type| -> Vec<PlannedOrderId> {
        let rows = world
            .lots()
            .values()
            .filter(|lot: &&PlannedLot| lot.order_type == order_type);
        rows.map(|lot| lot.id).collect()
    };
    let scope = if choices.below(2) == 0 {
        MaterialScope::Operation
    } else {
        MaterialScope::Order
    };
    let before = reserved(world);
    // Needs that this step serves. All others must keep their units.
    let mut served = BTreeSet::new();
    let mut replaced = false;
    match choices.below(10) {
        0 | 1 => {
            let plan = random_plan(world, choices);
            let mut other = world.clone();
            other.apply_plan(shuffled(&plan, choices)).unwrap();
            world.apply_plan(plan).unwrap();
            prop_assert_eq!(&*world, &other);
            queue(world);
            replaced = true;
        }
        2 => {
            if let Some(id) = choices.pick(&lots_of(world, OrderType::Purchase)) {
                world.place_purchase(id, date(0));
            }
        }
        3 => {
            let ids: Vec<_> = world.purchases().keys().copied().collect();
            if let Some(id) = choices.pick(&ids) {
                let row = world
                    .receive_purchase(id, midnight(1), Decimal::ONE)
                    .unwrap();
                expected.at(&row.node).purchased += row.quantity;
                expected.away += row.quantity;
            }
        }
        4 => {
            let keys: Vec<_> = world.processing().keys().copied().collect();
            if let Some(key) = choices.pick(&keys) {
                let claims = world.assignments().claims(key).to_vec();
                let row = world.release(key).unwrap();
                expected.at(&row.node).released += row.quantity;
                expected.away -= row.quantity;
                let mut rest = row.quantity;
                let after = reserved(world);
                for claim in claims {
                    let got = after[&claim.need] - before[&claim.need];
                    // Nobody later in the line gets units before this need has its share.
                    let open = world.assignments().need(claim.need).unwrap().open();
                    let share = claim.quantity.min(open - before[&claim.need]);
                    prop_assert_eq!(got, share.min(rest));
                    rest -= got;
                    served.insert(claim.need);
                }
                prop_assert_eq!(world.assignments().claims(key), []);
            }
        }
        5 => {
            // Order one and send one, which can be the same.
            if let Some(lot) = choices.pick(&lots_of(world, OrderType::Transfer)) {
                assert!(world.can_order(lot));
                let real = world.order_transfer(lot);
                let after = reserved(world);
                for item in [0, 1] {
                    let old = NeedKey::PlannedTransfer(lot, item);
                    // The need has another key and the same units.
                    let new = after.get(&NeedKey::Transfer(real, item));
                    prop_assert_eq!(before.get(&old), new);
                    served.insert(old);
                }
            }
            let ids: Vec<_> = world.ordered().keys().copied().collect();
            if let Some(real) = choices.pick(&ids)
                && world.can_dispatch(real).unwrap()
            {
                let mut sent = Vec::new();
                for key in [0, 1].map(|item| NeedKey::Transfer(real, item)) {
                    if let Some(need) = world.assignments().need(key) {
                        sent.push((need.node().clone(), need.open()));
                        served.insert(key);
                    }
                }
                let trip = Trip {
                    dispatch_at: midnight(0),
                    arrival_at: midnight(1),
                };
                world.dispatch(real, trip, value).unwrap();
                let row = &world.transfers()[&real];
                let units: Decimal = sent.iter().map(|(_, quantity)| *quantity).sum();
                prop_assert_eq!(row.value, units * Decimal::TWO);
                for (node, quantity) in sent {
                    expected.at(&node).sent += quantity;
                }
                expected.away += row.quantity;
            }
        }
        6 => {
            let ids: Vec<_> = world.transfers().keys().copied().collect();
            if let Some(id) = choices.pick(&ids) {
                let row = world.receive_transfer(id, midnight(1)).unwrap();
                expected.at(&row.node).transferred_in += row.quantity;
            }
        }
        7 => {
            let sale = SaleId(choices.below(world.sales().len()));
            if world.can_ship(sale).unwrap() {
                let row = world.sales()[sale.0].order.clone();
                let total = world.ship(sale, midnight(1), value).unwrap();
                prop_assert_eq!(total, row.quantity * Decimal::TWO);
                expected.at(&row.node).shipped += row.quantity;
                served.insert(NeedKey::Sale(sale, 0));
                prop_assert!(!world.can_ship(sale).unwrap());
            }
        }
        _ => {
            if let Some(id) = choices.pick(&lots_of(world, OrderType::Work))
                && (world.has_parts(WorkRef::Planned(id), 0, scope).unwrap()
                    || choices.below(4) == 0)
            {
                let needs = world.lots()[&id].lines.iter();
                served.extend(needs.map(|line| NeedKey::PlannedLine(id, line.requirement)));
                world.create_job(id);
            }
            let ids: Vec<_> = world.jobs().keys().copied().collect();
            if let Some(id) = choices.pick(&ids) {
                run_job(world, id, scope, expected, choices, &mut served)?;
            }
        }
    }
    world.check();
    expected.check(world)?;
    if !replaced {
        let after = reserved(world);
        for (key, quantity) in before.iter().filter(|(key, _)| !served.contains(key)) {
            prop_assert_eq!(after.get(key), Some(quantity), "{:?} lost its units", key);
        }
    }
    Ok(())
}

/// Moves one job forward: its next operation starts and ends, or the job is finished.
fn run_job(
    world: &mut World,
    id: sim_core::ids::JobId,
    scope: MaterialScope,
    expected: &mut Expected,
    choices: &mut Choices,
    served: &mut BTreeSet<NeedKey>,
) -> Result<(), TestCaseError> {
    let job = &world.jobs()[&id];
    let next = job
        .operations
        .iter()
        .position(|row| row.status == OperationStatus::Waiting);
    let Some(operation) = next else {
        let good = choices.portion(job.start_qty);
        let row = world
            .finish_job(id, good, midnight(1), Decimal::ONE)
            .unwrap();
        expected.at(&row.node).made += good;
        expected.away += good;
        return Ok(());
    };
    for (key, quantity) in world.parts(WorkRef::Job(id), operation, scope) {
        if let NeedKey::JobLine(_, line) = key
            && choices.below(4) == 0
        {
            let needed = match choices.below(4) {
                0 => Decimal::ZERO,
                1 => choices.portion(quantity) + units(1),
                _ => choices.portion(quantity),
            };
            world.set_needed(id, line, needed).unwrap();
            served.insert(key);
            world.check();
        }
    }
    if world.has_parts(WorkRef::Job(id), operation, scope).unwrap() {
        for index in world.take_parts(id, operation, scope, value).unwrap() {
            let line = &world.jobs()[&id].lines[index];
            prop_assert_eq!(line.value, line.needed * Decimal::TWO);
            expected.at(&line.node).used += line.needed;
            served.insert(NeedKey::JobLine(id, index));
        }
        world.start_operation(id, operation, run(Some("M1"), SchedTime(0), SchedTime(5)));
        world.check();
        world.end_operation(id, operation);
    }
    Ok(())
}

fn opening(choices: &mut Choices) -> Opening {
    let mut opening = Opening {
        stations: vec![ExtKey("M1".into())],
        ..Opening::default()
    };
    for index in 0..NODES {
        opening.stock.push((place(index), choices.quantity()));
        opening.stock.push((place(index), choices.quantity()));
        let key = index.to_string();
        opening
            .purchases
            .push(purchase(&key, &place(index), choices.quantity(), 1));
        opening
            .sales
            .push(sale(&key, &place(index), choices.quantity(), 1));
        opening.sales.push(sale(
            &format!("{index}b"),
            &place(index),
            choices.quantity(),
            1,
        ));
    }
    opening
}

proptest! {
    #![proptest_config(Config::with_cases(400))]

    #[test]
    fn row_29_random_events_keep_every_balance(start in any::<u64>(), steps in vec(any::<u64>(), 1..80)) {
        let mut choices = Choices(start);
        let opening = opening(&mut choices);
        let mut expected = Expected::default();
        for (node, quantity) in &opening.stock {
            expected.at(node).opening += *quantity;
        }
        let mut world = World::new(opening).unwrap();
        world.apply_plan(random_plan(&world, &mut choices)).unwrap();
        queue(&mut world);
        world.check();
        for seed in steps {
            step(&mut world, &mut expected, &mut Choices(seed))?;
        }
    }

    #[test]
    fn the_order_of_the_start_data_changes_nothing(start in any::<u64>()) {
        let mut choices = Choices(start);
        let rows = opening(&mut choices);
        let mut other = rows.clone();
        choices.shuffle(&mut other.stock);
        choices.shuffle(&mut other.purchases);
        choices.shuffle(&mut other.sales);
        choices.shuffle(&mut other.stations);
        prop_assert_eq!(World::new(rows).unwrap(), World::new(other).unwrap());
    }
}
