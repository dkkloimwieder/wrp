//! Pegs of real plans decide who may take which units.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a failed step stops the test"
)]

use std::collections::BTreeMap;

use mrp_core::fixture::SnapshotBuilder;
use mrp_core::{
    DemandOccurrence, DemandRef, EnabledSupply, ExtKey, OrderType, PlanningSnapshot, PoolNodeKey,
    SupplyOccurrence, SupplyType, plan_compact,
};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope::{Operation, Order};
use sched_core::shared::SupplyLinks::{Fixed, Shared};
use sched_core::{SchedTime, Trip};
use sim_core::SimError;
use sim_core::assign::{NewPlan, RouteLine, Routes, read_plan};
use sim_core::fixture::{date, lot, midnight, need, node, part, peg, purchase, run, sale};
use sim_core::ids::{
    JobId, NeedKey, PegSupply, PurchaseId, SaleId, SupplyKey, TransferId, WorkRef,
};
use sim_core::world::{OpenSale, Opening, QueuedOperation, World};

fn units(number: i64) -> Decimal {
    number.into()
}

// These tests check units only.
fn no_value(_: &PoolNodeKey, _: Decimal) -> Result<Decimal, SimError> {
    Ok(Decimal::ZERO)
}

fn demand_row(row: &OpenSale) -> DemandOccurrence {
    DemandOccurrence {
        durable_key: row.durable_key.clone(),
        demand: row.demand.clone(),
        node: row.node.clone(),
        need_date: row.need_date,
        quantity: row.quantity,
        fulfilled_qty: row.fulfilled_qty,
        priority: row.priority,
        enables_supply: None,
        parent: None,
        bom_operation_line_id: None,
    }
}

fn supply_row(
    supply_type: SupplyType,
    id: ExtKey,
    durable_key: String,
    node: &PoolNodeKey,
    quantity: Decimal,
    receipt: chrono::NaiveDate,
) -> SupplyOccurrence {
    SupplyOccurrence {
        mrp_dates: None,
        durable_key,
        supply_type,
        id,
        node: node.clone(),
        remaining_qty: quantity,
        start_qty: None,
        received_qty: Decimal::ZERO,
        withheld_qty: Decimal::ZERO,
        started: false,
        fixed_receipt_date: Some(receipt),
        wanted_date: None,
        revised_eta_date: None,
        available_date: Some(receipt),
        start_date: None,
        remaining_run_days: None,
        gr_processing_days: 0,
        firm_planned_order_type: None,
        src_site_location_id: None,
        item_source_id: None,
        vendor_id: Some(ExtKey("vendor".into())),
        bom_id: None,
        vendor_calendar_id: None,
    }
}

/// Fills a catalog with the state of the factory. The real planner input is another step.
fn planning(mut catalog: PlanningSnapshot, world: &World, today: u32) -> PlanningSnapshot {
    catalog.snapshot_date = date(today);
    for (node, balance) in world.stock().iter() {
        catalog.opening_stock.push(mrp_core::OpeningStock {
            node: node.clone(),
            free_qty: balance.usable(),
            expiring: BTreeMap::new(),
            hard_inventory: BTreeMap::new(),
        });
    }
    for (id, row) in world.purchases() {
        catalog.supplies.push(supply_row(
            SupplyType::PurchaseOrderLine,
            id.key(),
            id.durable_key(),
            &row.node,
            row.quantity,
            row.promised_date,
        ));
    }
    for (id, job) in world.jobs() {
        let mut row = supply_row(
            SupplyType::WorkOrder,
            id.key(),
            id.durable_key(),
            &job.node,
            job.quantity,
            job.receipt_date.max(date(today)),
        );
        row.start_date = Some(date(today));
        row.remaining_run_days = Some(0);
        catalog.supplies.push(row);
        for (index, line) in job.lines.iter().enumerate().filter(|(_, line)| !line.taken) {
            catalog.demands.push(DemandOccurrence {
                durable_key: id.line_durable_key(10, index),
                demand: DemandRef::WorkOrderOperationLine(id.line_key(index)),
                node: PoolNodeKey::clone(&line.node),
                need_date: date(today),
                quantity: line.needed,
                fulfilled_qty: Decimal::ZERO,
                priority: 0,
                enables_supply: Some(EnabledSupply::WorkOrder(id.key())),
                parent: None,
                bom_operation_line_id: None,
            });
        }
    }
    for sale in world
        .sales()
        .iter()
        .filter(|sale| sale.shipped_at.is_none())
    {
        catalog.demands.push(demand_row(&sale.order));
    }
    catalog
}

/// Plans one day and gives the plan to the factory.
fn replan(catalog: &PlanningSnapshot, routes: &Routes, world: &mut World, today: u32) {
    let input = planning(catalog.clone(), world, today);
    let result = plan_compact(&input).unwrap();
    let plan = read_plan(&result, world, routes, Fixed, |_| Ok(midnight(today))).unwrap();
    world.apply_plan(plan).unwrap();
    world.check();
}

/// Gives every BOM line a key and the operation of its position in the revision.
fn routes(catalog: &PlanningSnapshot) -> Routes {
    let mut routes = Routes::default();
    for bom in &catalog.boms {
        let count = bom.components.len().max(1);
        routes.operations.insert(bom.id.clone(), count);
        for (operation, line) in bom.components.iter().enumerate() {
            let row = RouteLine {
                bom_revision_id: bom.id.clone(),
                operation,
                durable_key: format!("line {}", line.component_item_id.0).into(),
            };
            routes.lines.insert(line.bom_operation_line_id.clone(), row);
        }
    }
    routes
}

/// Receives a purchase and makes its goods usable at once.
fn arrive(world: &mut World, id: u64, at: SchedTime) {
    world
        .receive_purchase(PurchaseId(id), at, Decimal::ZERO)
        .unwrap();
    world.release(SupplyKey::Purchase(PurchaseId(id))).unwrap();
    world.check();
}

fn queue_all(world: &mut World, work: WorkRef, operations: usize) {
    let queue = (0..operations)
        .map(|operation| QueuedOperation {
            work,
            operation,
            start_at: midnight(0),
            end_at: midnight(1),
        })
        .collect();
    world.set_queues(BTreeMap::new(), queue);
}

/// A makes 1 P + 1 Q. A sale needs P later than the job.
fn two_parts() -> (PlanningSnapshot, World) {
    let mut catalog = SnapshotBuilder::default();
    let [a, p, q] = ["A", "P", "Q"].map(|item| catalog.item(item));
    let revision = catalog.bom(&a);
    catalog.component(&revision, &p, 1);
    catalog.component(&revision, &q, 1);
    catalog.make(&a, &revision, 0);
    catalog.buy(&p, 5);
    catalog.buy(&q, 5);
    let world = World::new(Opening {
        stock: vec![(p.clone(), units(1))],
        purchases: vec![purchase("1", &q, 1, 2), purchase("2", &p, 1, 3)],
        sales: vec![sale("1", &a, 1, 0), sale("2", &p, 1, 1)],
        ..Opening::default()
    })
    .unwrap();
    (catalog.build(), world)
}

#[test]
fn row_26_a_sale_never_takes_the_parts_of_a_waiting_job() {
    let (catalog, mut world) = two_parts();
    let p = node("P", "site");
    let sale_of_p = SaleId(1);
    replan(&catalog, &routes(&catalog), &mut world, 0);
    let [lot] = world.lots().values().collect::<Vec<_>>()[..] else {
        panic!("one lot of A, got {:?}", world.lots())
    };
    let work = WorkRef::Planned(lot.id);
    let lot = lot.id;

    // Day 0 and 1: P is in stock but belongs to the job.
    assert_eq!(world.stock().balance(&p).usable(), units(1));
    assert_eq!(world.stock().balance(&p).free(), units(0));
    assert!(!world.has_parts(work, 0, Order).unwrap());
    assert!(!world.can_ship(sale_of_p).unwrap());

    // Day 2: Q arrives and the job starts.
    arrive(&mut world, 1, midnight(2));
    assert!(!world.can_ship(sale_of_p).unwrap());
    assert!(world.has_parts(work, 0, Order).unwrap());
    let job = world.create_job(lot);
    world.check();
    assert_eq!(world.take_parts(job, 0, Order, no_value).unwrap(), [0, 1]);
    world.check();
    assert!(!world.can_ship(sale_of_p).unwrap());

    // Day 3: the receipt belongs to the sale.
    arrive(&mut world, 2, midnight(3));
    assert_eq!(world.stock().balance(&p).reserved(), units(1));
    assert!(world.can_ship(sale_of_p).unwrap());
    world.ship(sale_of_p, midnight(3), no_value).unwrap();
    world.check();
    assert_eq!(world.sales()[1].shipped_at, Some(midnight(3)));
    assert_eq!(world.stock().balance(&p).usable(), units(0));
}

#[test]
fn a_short_arrival_serves_date_then_key() {
    let mut catalog = SnapshotBuilder::default();
    let p = catalog.item("P");
    catalog.buy(&p, 9);
    let mut sales = vec![
        sale("1", &p, 4, 5),
        sale("2", &p, 4, 4),
        sale("3", &p, 4, 4),
        sale("4", &p, 4, 4),
    ];
    sales[0].priority = -5;
    sales[3].priority = -1;
    let mut world = World::new(Opening {
        purchases: vec![purchase("1", &p, 16, 3)],
        sales,
        ..Opening::default()
    })
    .unwrap();
    replan(&catalog.build(), &Routes::default(), &mut world, 0);
    let supply = SupplyKey::Purchase(PurchaseId(1));
    let line: Vec<_> = world
        .assignments()
        .claims(supply)
        .iter()
        .map(|c| c.need)
        .collect();
    assert_eq!(
        line,
        [1, 2, 3, 0].map(|index| NeedKey::Sale(SaleId(index), 0))
    );

    // A job is the only supply that can bring fewer units than planned.
    let mut lots = vec![lot(1, OrderType::Work, &p, 16)];
    lots[0].operations = 1;
    let keys = [3, 1, 2, 0].map(|index| NeedKey::Sale(SaleId(index), 0));
    let rows = (1..).zip(keys);
    let made = PegSupply::Order(SupplyKey::Planned(lots[0].id));
    let plan = NewPlan {
        links: sched_core::shared::SupplyLinks::Fixed,
        needs: rows.map(|(rank, key)| need(key, rank, &p, 4)).collect(),
        pegs: keys.map(|key| peg(key, made, 4)).to_vec(),
        lots,
    };
    let id = plan.lots[0].id;
    world.apply_plan(plan).unwrap();
    let job = world.create_job(id);
    queue_all(&mut world, WorkRef::Job(job), 1);
    world.start_operation(job, 0, run(None, midnight(0), midnight(0)));
    world.end_operation(job, 0);
    world
        .finish_job(job, units(10), midnight(3), units(0))
        .unwrap();
    world.release(SupplyKey::Job(job)).unwrap();
    world.check();
    let reserved = keys.map(|key| world.assignments().need(key).unwrap().reserved());
    assert_eq!(reserved, [4, 4, 2, 0].map(units));
    assert_eq!(world.stock().balance(&p).free(), units(0));
    assert!(world.can_ship(SaleId(3)).unwrap());
    assert!(!world.can_ship(SaleId(2)).unwrap());
}

#[test]
fn a_sale_from_free_units_leaves_no_reservation() {
    let p = node("P", "site");
    let mut world = World::new(Opening {
        stock: vec![(p.clone(), units(3))],
        purchases: vec![purchase("1", &p, 5, 2)],
        sales: vec![sale("1", &p, 3, 1), sale("2", &p, 4, 1)],
        ..Opening::default()
    })
    .unwrap();
    let [first, second] = [0, 1].map(|index| NeedKey::Sale(SaleId(index), 0));
    let supply = PegSupply::Order(SupplyKey::Purchase(PurchaseId(1)));
    world
        .apply_plan(NewPlan {
            links: sched_core::shared::SupplyLinks::Fixed,
            lots: vec![],
            needs: vec![need(first, 1, &p, 3), need(second, 2, &p, 4)],
            pegs: vec![peg(first, supply, 3), peg(second, supply, 2)],
        })
        .unwrap();
    // The purchase is not there, but nobody owns the units in stock.
    assert!(world.can_ship(SaleId(0)).unwrap());
    world.ship(SaleId(0), midnight(1), no_value).unwrap();
    world.check();
    assert!(world.assignments().need(first).is_none());
    let claims = world
        .assignments()
        .claims(SupplyKey::Purchase(PurchaseId(1)));
    assert_eq!(claims.iter().map(|c| c.need).collect::<Vec<_>>(), [second]);

    arrive(&mut world, 1, midnight(2));
    let balance = world.stock().balance(&p);
    assert_eq!((balance.reserved(), balance.free()), (units(2), units(3)));
    assert_eq!(world.assignments().coming().len(), 0);
    // The second sale owns two units and finds the other two free.
    world.ship(SaleId(1), midnight(2), no_value).unwrap();
    world.check();
    assert_eq!(world.stock().balance(&p).usable(), units(1));
}

#[test]
fn two_lines_of_one_job_share_the_free_units() {
    let p = node("P", "site");
    let mut world = World::new(Opening {
        stock: vec![(p.clone(), units(5))],
        ..Opening::default()
    })
    .unwrap();
    let mut row = lot(1, OrderType::Work, &node("A", "site"), 1);
    let first = part(&mut row, 1, 0, &p, 3);
    let second = part(&mut row, 2, 0, &p, 3);
    let work = WorkRef::Planned(row.id);
    world
        .apply_plan(NewPlan {
            links: sched_core::shared::SupplyLinks::Fixed,
            lots: vec![row],
            needs: vec![first.clone(), second],
            pegs: vec![peg(first.key, PegSupply::Stock, 1)],
        })
        .unwrap();
    // Each line alone finds enough. Together they need 6 of 5 units.
    assert!(!world.has_parts(work, 0, Operation).unwrap());
}

#[test]
fn a_forecast_keeps_its_units_until_the_next_plan() {
    let mut catalog = SnapshotBuilder::default();
    let p = catalog.item("P");
    catalog.buy(&p, 9);
    catalog.forecast(&p, 5, 1);
    let mut world = World::new(Opening {
        stock: vec![(p.clone(), units(5))],
        sales: vec![sale("1", &p, 5, 30)],
        ..Opening::default()
    })
    .unwrap();
    replan(&catalog.build(), &Routes::default(), &mut world, 0);
    assert_eq!(world.stock().balance(&p).reserved(), units(5));
    assert!(!world.can_ship(SaleId(0)).unwrap());
}

#[test]
fn a_phantom_ships_when_all_parts_are_there_and_gives_its_parts_a_path() {
    let mut catalog = SnapshotBuilder::default();
    let [a, kit, p, q, r] = ["A", "KIT", "P", "Q", "R"].map(|item| catalog.item(item));
    let of_kit = catalog.bom(&kit);
    catalog.component(&of_kit, &p, 1);
    catalog.component(&of_kit, &q, 2);
    catalog.make(&kit, &of_kit, 0);
    let of_a = catalog.bom(&a);
    catalog.component(&of_a, &r, 1);
    catalog.component(&of_a, &kit, 1);
    catalog.make(&a, &of_a, 0);
    for item in [&p, &q, &r] {
        catalog.buy(item, 9);
    }
    let mut catalog = catalog.build();
    for policy in &mut catalog.policies {
        policy.phantom = policy.item_id == kit.item_id;
    }
    let mut world = World::new(Opening {
        stock: vec![
            (p.clone(), units(9)),
            (q.clone(), units(1)),
            (r.clone(), units(9)),
        ],
        purchases: vec![purchase("1", &q, 9, 1)],
        sales: vec![sale("1", &kit, 1, 0), sale("2", &a, 1, 2)],
        ..Opening::default()
    })
    .unwrap();
    let mut routes = routes(&catalog);
    let of_q = &catalog.boms[0].components[1].bom_operation_line_id;
    routes.lines.get_mut(of_q).unwrap().durable_key = "".into();
    replan(&catalog, &routes, &mut world, 0);

    let keys: Vec<_> = world.assignments().needs().map(|(key, _)| key).collect();
    assert!(
        keys.contains(&NeedKey::Sale(SaleId(0), 0)) && keys.contains(&NeedKey::Sale(SaleId(0), 1))
    );
    assert!(!world.can_ship(SaleId(0)).unwrap());
    arrive(&mut world, 1, midnight(1));
    world.ship(SaleId(0), midnight(1), no_value).unwrap();
    world.check();
    assert_eq!(world.stock().balance(&p).usable(), units(8));
    assert_eq!(world.stock().balance(&q).usable(), units(8));

    let lot = world.lots().values().find(|lot| *lot.node == a).unwrap();
    let mut lines: Vec<_> = lot
        .lines
        .iter()
        .map(|line| {
            (
                line.node.item_id.0.as_str(),
                line.operation,
                line.path.join(" > "),
            )
        })
        .collect();
    lines.sort_unstable();
    // The kit is a part of the second operation. Conversion gives its parts to the first.
    let q_path = format!("line KIT > {}", of_q.0);
    assert_eq!(
        lines,
        [
            ("P", 0, "line KIT > line P".to_owned()),
            ("Q", 0, q_path),
            ("R", 0, "line R".to_owned()),
        ]
    );
}

#[test]
fn a_transfer_of_a_phantom_sends_every_part_together() {
    let mut catalog = SnapshotBuilder::default();
    let origin = catalog.site(&ExtKey("daily".into()));
    let [kit, bolt, plate] = ["KIT", "BOLT", "PLATE"].map(|item| catalog.item_at(item, &origin));
    let revision = catalog.bom(&kit);
    catalog.component(&revision, &bolt, 1);
    catalog.component(&revision, &plate, 2);
    catalog.make(&kit, &revision, 0);
    catalog.buy(&bolt, 9);
    catalog.buy(&plate, 9);
    // The kit is a phantom at its origin only.
    let received = catalog.item("KIT");
    catalog.transfer(&received, &origin, 2);
    let mut catalog = catalog.build();
    catalog.policies[0].phantom = true;
    let mut world = World::new(Opening {
        stock: vec![(bolt.clone(), units(9)), (plate.clone(), units(1))],
        purchases: vec![purchase("1", &plate, 8, 1)],
        sales: vec![sale("1", &received, 4, 9)],
        ..Opening::default()
    })
    .unwrap();
    replan(&catalog, &routes(&catalog), &mut world, 0);
    let [lot] = world.lots().keys().copied().collect::<Vec<_>>()[..] else {
        panic!("one transfer, got {:?}", world.lots())
    };
    assert_eq!(world.lots()[&lot].order_type, OrderType::Transfer);
    let real = world.order_transfer(lot);
    world.check();
    assert!(!world.can_dispatch(real).unwrap());
    arrive(&mut world, 1, midnight(1));
    assert!(world.can_dispatch(real).unwrap());

    let trip = Trip {
        dispatch_at: midnight(1),
        arrival_at: midnight(3),
    };
    let value = |node: &PoolNodeKey, quantity: Decimal| {
        Ok(quantity * units(if *node == bolt { 3 } else { 5 }))
    };
    world.dispatch(real, trip, value).unwrap();
    world.check();
    let row = &world.transfers()[&real];
    assert_eq!(row.origin_site_location_id, origin);
    // 4 bolts and 8 plates leave, 4 kits arrive.
    assert_eq!((row.quantity, row.value), (units(4), units(4 * 3 + 8 * 5)));
    assert_eq!(world.stock().balance(&bolt).usable(), units(5));
    assert_eq!(world.stock().balance(&plate).usable(), units(1));
    world.receive_transfer(real, midnight(3)).unwrap();
    world.release(SupplyKey::Transfer(real)).unwrap();
    world.check();
    assert!(world.can_ship(SaleId(0)).unwrap());
}

#[test]
fn a_job_keeps_its_parts_and_plans_the_others_again() {
    let (catalog, mut world) = two_parts();
    let routes = routes(&catalog);
    replan(&catalog, &routes, &mut world, 0);
    let lot = *world.lots().keys().next().unwrap();
    let job = world.create_job(lot);
    // P belongs to the first operation, Q to the second.
    assert!(world.has_parts(WorkRef::Job(job), 0, Operation).unwrap());
    assert!(!world.has_parts(WorkRef::Job(job), 0, Order).unwrap());
    let value = |_: &PoolNodeKey, quantity: Decimal| Ok(quantity * units(4));
    assert_eq!(world.take_parts(job, 0, Operation, value).unwrap(), [0]);
    assert_eq!(world.jobs()[&job].lines[0].value, units(4));

    replan(&catalog, &routes, &mut world, 1);
    // The plan has no second lot and no need for the part that the job has.
    assert!(
        world
            .lots()
            .values()
            .all(|lot| lot.order_type == OrderType::Purchase)
    );
    let needs: Vec<_> = world.assignments().needs().map(|(key, _)| key).collect();
    assert!(!needs.contains(&NeedKey::JobLine(job, 0)));
    let open = world.assignments().need(NeedKey::JobLine(job, 1)).unwrap();
    assert_eq!(open.suppliers(), [SupplyKey::Purchase(PurchaseId(1))]);
    let sale_of_a = world
        .assignments()
        .need(NeedKey::Sale(SaleId(0), 0))
        .unwrap();
    assert_eq!(sale_of_a.suppliers(), [SupplyKey::Job(job)]);
}

#[test]
fn a_real_need_changes_the_reservation() {
    let (catalog, mut world) = two_parts();
    replan(&catalog, &routes(&catalog), &mut world, 0);
    let lot = *world.lots().keys().next().unwrap();
    let job = world.create_job(lot);
    let p = node("P", "site");
    world.set_needed(job, 0, "1.1".parse().unwrap()).unwrap();
    world.check();
    assert!(!world.has_parts(WorkRef::Job(job), 0, Operation).unwrap());
    // The job takes nothing, but its unit stays reserved.
    assert_eq!(world.stock().balance(&p).reserved(), units(1));
    world.set_needed(job, 0, "0.4".parse().unwrap()).unwrap();
    world.check();
    assert_eq!(world.stock().balance(&p).free(), "0.6".parse().unwrap());
    world.take_parts(job, 0, Operation, no_value).unwrap();
    world.check();
    assert_eq!(world.stock().balance(&p).free(), "0.6".parse().unwrap());
}

#[test]
fn a_part_that_the_job_does_not_need_never_stops_it() {
    let (catalog, mut world) = two_parts();
    replan(&catalog, &routes(&catalog), &mut world, 0);
    let lot = *world.lots().keys().next().unwrap();
    let job = world.create_job(lot);
    // Q is not there. A small use factor rounds its need to zero.
    assert!(!world.has_parts(WorkRef::Job(job), 1, Operation).unwrap());
    world.set_needed(job, 1, units(0)).unwrap();
    world.check();
    let line = &world.jobs()[&job].lines[1];
    assert_eq!((line.needed, line.value), (units(0), units(0)));
    // The coming unit of Q belongs to nobody now.
    let purchase = SupplyKey::Purchase(PurchaseId(1));
    assert_eq!(world.assignments().claims(purchase), []);

    queue_all(&mut world, WorkRef::Job(job), 2);
    assert!(world.has_parts(WorkRef::Job(job), 0, Order).unwrap());
    assert_eq!(world.take_parts(job, 0, Order, no_value).unwrap(), [0]);
    for operation in [0, 1] {
        assert!(
            world
                .has_parts(WorkRef::Job(job), operation, Order)
                .unwrap()
        );
        world.start_operation(job, operation, run(None, midnight(0), midnight(0)));
        world.end_operation(job, operation);
    }
    world
        .finish_job(job, units(1), midnight(0), units(0))
        .unwrap();
    world.check();
    arrive(&mut world, 1, midnight(2));
    assert_eq!(world.stock().balance(&node("Q", "site")).free(), units(1));
}

#[test]
fn a_transfer_leaves_once_and_brings_its_value() {
    let [west, east] = ["WEST", "EAST"].map(|site| node("P", site));
    let mut world = World::new(Opening {
        stock: vec![(west.clone(), units(8))],
        sales: vec![sale("1", &east, 6, 2)],
        ..Opening::default()
    })
    .unwrap();
    let row = lot(1, OrderType::Transfer, &east, 6);
    let (id, sent) = (row.id, NeedKey::PlannedTransfer(row.id, 0));
    let sold = NeedKey::Sale(SaleId(0), 0);
    let supply = PegSupply::Order(SupplyKey::Planned(id));
    world
        .apply_plan(NewPlan {
            links: sched_core::shared::SupplyLinks::Fixed,
            lots: vec![row],
            needs: vec![need(sold, 1, &east, 6), need(sent, 2, &west, 6)],
            pegs: vec![peg(sold, supply, 6), peg(sent, PegSupply::Stock, 6)],
        })
        .unwrap();
    let real = world.order_transfer(id);
    world.check();
    assert_eq!(real, TransferId(1));
    assert_eq!(world.stock().balance(&west).reserved(), units(6));
    assert!(world.can_dispatch(real).unwrap());
    let trip = Trip {
        dispatch_at: midnight(0),
        arrival_at: midnight(2),
    };
    world
        .dispatch(real, trip, |from, quantity| {
            assert_eq!(*from, west);
            Ok(quantity * units(3))
        })
        .unwrap();
    world.check();
    assert!(world.ordered().is_empty());
    assert_eq!(world.stock().balance(&west).usable(), units(2));
    assert_eq!(world.stock().balance(&east).processing(), units(0));
    let on_the_way = &world.transfers()[&real];
    assert_eq!((on_the_way.count, on_the_way.value), (1, units(18)));

    // A delay is real at once, but the planner sees only the promise.
    world.set_transfer_times(real, midnight(2), midnight(4));
    assert_eq!(world.transfers()[&real].promised_arrival_at, midnight(2));
    world.receive_transfer(real, midnight(5)).unwrap();
    world.check();
    assert_eq!(world.stock().balance(&east).processing(), units(6));
    assert!(!world.can_ship(SaleId(0)).unwrap());
    let lot = world.release(SupplyKey::Transfer(real)).unwrap();
    assert_eq!((lot.usable_at, lot.value), (midnight(5), units(18)));
    world.check();
    assert!(world.can_ship(SaleId(0)).unwrap());
}

#[test]
fn a_job_without_good_units_leaves_its_needs_open() {
    let a = node("A", "site");
    let mut world = World::new(Opening {
        sales: vec![sale("1", &a, 2, 0)],
        stations: vec![sched_core::ExtKey("M1".into())],
        ..Opening::default()
    })
    .unwrap();
    let mut row = lot(1, OrderType::Work, &a, 2);
    row.operations = 2;
    let (id, sold) = (row.id, NeedKey::Sale(SaleId(0), 0));
    let supply = PegSupply::Order(SupplyKey::Planned(id));
    world
        .apply_plan(NewPlan {
            links: sched_core::shared::SupplyLinks::Fixed,
            lots: vec![row],
            needs: vec![need(sold, 1, &a, 2)],
            pegs: vec![peg(sold, supply, 2)],
        })
        .unwrap();
    let entry = |operation, start: i64, end: i64| QueuedOperation {
        work: WorkRef::Planned(id),
        operation,
        start_at: SchedTime(start),
        end_at: SchedTime(end),
    };
    let station = sched_core::ExtKey("M1".into());
    let queue = vec![entry(0, 0, 100), entry(1, 100, 200)];
    world.set_queues(BTreeMap::from([(station.clone(), queue)]), vec![]);

    let job = world.create_job(id);
    assert_eq!(world.stations()[&station].queue[0].work, WorkRef::Job(job));
    assert_eq!(
        world.jobs()[&job].operations[1].scheduled_start_at,
        Some(SchedTime(100))
    );
    world.start_operation(job, 0, run(Some("M1"), SchedTime(0), SchedTime(90)));
    world.check();
    assert_eq!(world.stations()[&station].running, Some((job, 0)));
    world.end_operation(job, 0);
    assert!(world.stations()[&station].ended_early);
    world.start_operation(job, 1, run(Some("M1"), SchedTime(90), SchedTime(200)));
    world.end_operation(job, 1);
    assert!(!world.stations()[&station].ended_early);
    assert!(world.stations()[&station].queue.is_empty());

    let done = world
        .finish_job(job, units(0), SchedTime(200), units(0))
        .unwrap();
    world.check();
    assert_eq!(done.start_qty, units(2));
    assert!(world.processing().is_empty() && world.jobs().is_empty());
    assert_eq!(world.assignments().need(sold).unwrap().suppliers(), []);
    assert!(!world.can_ship(SaleId(0)).unwrap());
}

#[test]
fn a_plan_that_does_not_fit_the_factory_is_an_error() {
    let p = node("P", "site");
    let start = World::new(Opening {
        stock: vec![(p.clone(), units(1))],
        sales: vec![sale("1", &p, 3, 0)],
        ..Opening::default()
    })
    .unwrap();
    let sold = NeedKey::Sale(SaleId(0), 0);
    let ghost = NeedKey::Sale(SaleId(1), 0);
    let missing = PegSupply::Order(SupplyKey::Purchase(PurchaseId(1)));
    let stock = PegSupply::Stock;
    let row = |quantity: i64| need(sold, 1, &p, quantity);
    for (needs, pegs) in [
        (vec![row(2)], vec![]),
        (vec![row(3), row(3)], vec![]),
        (vec![need(ghost, 1, &p, 3)], vec![]),
        (vec![], vec![peg(sold, stock, 1)]),
        (vec![row(3)], vec![peg(sold, stock, 2)]),
        (vec![row(3)], vec![peg(sold, stock, 1), peg(sold, stock, 3)]),
        (vec![row(3)], vec![peg(sold, stock, 0)]),
        (vec![row(3)], vec![peg(sold, missing, 1)]),
    ] {
        let plan = NewPlan {
            links: sched_core::shared::SupplyLinks::Fixed,
            lots: vec![],
            needs,
            pegs,
        };
        let error = start.clone().apply_plan(plan.clone()).unwrap_err();
        assert!(error.is_invalid_plan(), "{plan:?}: {error}");
    }

    // Coming orders have a quantity and a node too, before and in processing.
    let q = node("Q", "site");
    let mut coming = World::new(Opening {
        purchases: vec![purchase("1", &p, 5, 2), purchase("2", &q, 5, 2)],
        sales: vec![sale("1", &p, 5, 0), sale("2", &p, 5, 0)],
        ..Opening::default()
    })
    .unwrap();
    let other = NeedKey::Sale(SaleId(1), 0);
    let of_q = PegSupply::Order(SupplyKey::Purchase(PurchaseId(2)));
    for _ in ["on its way", "in processing"] {
        for (pegs, valid) in [
            (vec![peg(sold, missing, 3), peg(other, missing, 2)], true),
            (vec![peg(sold, missing, 3), peg(other, missing, 3)], false),
            (vec![peg(sold, of_q, 1)], false),
        ] {
            let plan = NewPlan {
                needs: vec![need(sold, 1, &p, 5), need(other, 2, &p, 5)],
                pegs,
                ..NewPlan::default()
            };
            match coming.clone().apply_plan(plan.clone()) {
                Ok(()) => assert!(valid, "{plan:?}"),
                Err(error) => assert!(!valid && error.is_invalid_plan(), "{plan:?}: {error}"),
            }
        }
        for id in [1, 2].map(PurchaseId) {
            if coming.purchases().contains_key(&id) {
                coming.receive_purchase(id, midnight(2), units(0)).unwrap();
            }
        }
    }
    // A planned lot gives away its own units only.
    let made = PegSupply::Order(SupplyKey::Planned(mrp_core::PlannedOrderId(1)));
    let plan = NewPlan {
        links: sched_core::shared::SupplyLinks::Fixed,
        lots: vec![lot(1, OrderType::Work, &p, 4)],
        needs: vec![need(sold, 1, &p, 5)],
        pegs: vec![peg(sold, made, 5)],
    };
    assert!(coming.apply_plan(plan).unwrap_err().is_invalid_plan());

    // The stock has the units, but the sale needs fewer.
    let mut rich = World::new(Opening {
        stock: vec![(p.clone(), units(9))],
        sales: vec![sale("1", &p, 3, 0)],
        ..Opening::default()
    })
    .unwrap();
    let plan = NewPlan {
        needs: vec![row(3)],
        pegs: vec![peg(sold, stock, 2), peg(sold, stock, 2)],
        ..NewPlan::default()
    };
    assert!(rich.apply_plan(plan).unwrap_err().is_invalid_plan());

    // A lot cannot start later if its part has no need.
    let mut row = lot(1, OrderType::Work, &node("A", "site"), 1);
    part(&mut row, 1, 0, &p, 1);
    let plan = NewPlan {
        lots: vec![row],
        ..NewPlan::default()
    };
    assert!(rich.apply_plan(plan).unwrap_err().is_invalid_plan());
}

#[test]
fn wrong_start_data_is_an_error() {
    let p = node("P", "site");
    let error = |opening| World::new(opening).unwrap_err();
    let sales = |list| Opening {
        sales: list,
        ..Opening::default()
    };
    let purchases = |list| Opening {
        purchases: list,
        ..Opening::default()
    };
    let stock = Opening {
        stock: vec![(p.clone(), units(-1))],
        ..Opening::default()
    };
    for opening in [
        stock,
        sales(vec![sale("1", &p, 0, 0)]),
        sales(vec![sale("1", &p, 1, 0), sale("1", &p, 1, 0)]),
        purchases(vec![purchase("1", &p, 0, 0)]),
        purchases(vec![purchase("1", &p, 1, 0), purchase("1", &p, 1, 0)]),
    ] {
        assert!(error(opening).is_invalid_start());
    }
}

#[test]
fn numbers_are_unique_and_sort_by_creation() {
    let keys: Vec<_> = [9, 10, 123_456].map(|n| JobId(n).durable_key()).to_vec();
    assert!(keys.is_sorted());
    assert_eq!(PurchaseId(7).durable_key(), "order:000000000007/0000000001");
    assert_eq!(JobId(7).work_key(), "work:WO-000000000007");
    let line = JobId(7).line_key(12);
    assert_eq!(JobId::from_line_key(&line), Some((JobId(7), 12)));
    for text in [
        "7/12",
        "000000000007/012",
        "000000000007",
        "000000000007/-1",
    ] {
        assert_eq!(JobId::from_line_key(&ExtKey(text.into())), None, "{text}");
    }
    for work in [
        WorkRef::Job(JobId(3)),
        WorkRef::Planned(mrp_core::PlannedOrderId(3)),
    ] {
        assert_eq!(WorkRef::from_order_ref(&work.order_ref()), Some(work));
    }

    // Open purchases get the first numbers in the order of their keys.
    let p = node("P", "site");
    let mut world = World::new(Opening {
        purchases: vec![purchase("b", &p, 2, 0), purchase("a", &p, 1, 0)],
        ..Opening::default()
    })
    .unwrap();
    assert_eq!(world.purchases()[&PurchaseId(1)].quantity, units(1));
    let lots = vec![
        lot(1, OrderType::Purchase, &p, 5),
        lot(2, OrderType::Work, &p, 5),
        lot(3, OrderType::Purchase, &node("P", "other"), 5),
    ];
    let ids = [1, 2, 3].map(mrp_core::PlannedOrderId);
    world
        .apply_plan(NewPlan {
            lots,
            ..NewPlan::default()
        })
        .unwrap();
    assert_eq!(world.create_job(ids[1]), JobId(3));
    assert_eq!(world.place_purchase(ids[0], date(0)), PurchaseId(4));
    assert_eq!(world.place_purchase(ids[2], date(0)), PurchaseId(5));
    let counts: Vec<_> = world.purchases().values().map(|p| p.count).collect();
    assert_eq!(counts, [1, 2, 3, 1]);
    assert_eq!(world.jobs()[&JobId(3)].count, 1);
}

#[test]
fn jobs_transfers_and_sales_can_take_only_unbound_stock() {
    for kind in [OrderType::Work, OrderType::Transfer, OrderType::Purchase] {
        for (links, hard) in [
            (Shared, false),
            (Shared, true),
            (Fixed, false),
            (Fixed, true),
        ] {
            let mut b = SnapshotBuilder::default();
            let p = b.item("P");
            b.buy(&p, 3);
            let product = match kind {
                OrderType::Work => {
                    let a = b.item("A");
                    let revision = b.bom(&a);
                    b.component(&revision, &p, 1);
                    b.make(&a, &revision, 0);
                    a
                }
                OrderType::Transfer => {
                    let site = b.site(&ExtKey("daily".into()));
                    let a = b.item_at("P", &site);
                    b.transfer(&a, &p.site_location_id, 1);
                    a
                }
                OrderType::Purchase => p.clone(),
            };
            let first = sale("1", &p, 4, 0);
            if hard {
                let stock = b.hard_inventory(&p, 4);
                b.hard_allocation(&stock, &first.demand, 4);
            } else {
                b.free_stock(&p, 4);
            }
            let mut world = World::new(Opening {
                stock: vec![(p.clone(), units(4))],
                sales: vec![first, sale("2", &product, 4, 6)],
                ..Opening::default()
            })
            .unwrap();
            let mut input = b.build();
            input
                .demands
                .extend(world.sales().iter().map(|s| demand_row(&s.order)));
            let result = plan_compact(&input).unwrap();
            let plan =
                read_plan(&result, &world, &routes(&input), links, |_| Ok(midnight(0))).unwrap();
            assert!(plan.pegs.iter().any(
                |peg| peg.need == NeedKey::Sale(SaleId(0), 0) && peg.supply == PegSupply::Stock
            ));
            world.apply_plan(plan).unwrap();
            let allowed = links == Shared && !hard;
            let lot = world
                .lots()
                .values()
                .find(|o| o.order_type == kind)
                .unwrap()
                .id;
            match kind {
                OrderType::Work => {
                    let job = world.create_job(lot);
                    assert_eq!(
                        world.has_parts(WorkRef::Job(job), 0, Operation).unwrap(),
                        allowed
                    );
                    if allowed {
                        world.take_parts(job, 0, Operation, no_value).unwrap();
                    }
                }
                OrderType::Transfer => {
                    let id = world.order_transfer(lot);
                    assert_eq!(world.can_dispatch(id).unwrap(), allowed);
                    if allowed {
                        world
                            .dispatch(
                                id,
                                Trip {
                                    dispatch_at: midnight(0),
                                    arrival_at: midnight(1),
                                },
                                no_value,
                            )
                            .unwrap();
                    }
                }
                OrderType::Purchase => {
                    assert_eq!(world.can_ship(SaleId(1)).unwrap(), allowed);
                    if allowed {
                        world.ship(SaleId(1), midnight(0), no_value).unwrap();
                    }
                }
            }
            assert_eq!(world.can_ship(SaleId(0)).unwrap(), !allowed);
            world.check();
        }
    }
}

#[test]
fn sale_can_use_safety_stock_and_stock_pegged_to_a_forecast() {
    let mut b = SnapshotBuilder::default();
    let p = b.item("P");
    b.buy(&p, 10);
    b.forecast(&p, 4, 0);
    let mut catalog = b.build();
    catalog.policies[0].safety_stock_qty = units(4);
    let mut world = World::new(Opening {
        stock: vec![(p.clone(), units(8))],
        sales: vec![sale("1", &p, 8, 30)],
        ..Opening::default()
    })
    .unwrap();
    let input = planning(catalog, &world, 0);
    let result = plan_compact(&input).unwrap();
    let plan = read_plan(&result, &world, &Routes::default(), Shared, |_| {
        Ok(midnight(0))
    })
    .unwrap();
    assert!(
        plan.pegs
            .iter()
            .any(|peg| matches!(peg.need, NeedKey::Other(_)) && peg.supply == PegSupply::Stock)
    );
    world.apply_plan(plan).unwrap();
    assert!(world.can_ship(SaleId(0)).unwrap());
    world.ship(SaleId(0), midnight(0), no_value).unwrap();
    assert_eq!(world.stock().balance(&p).usable(), Decimal::ZERO);
}
