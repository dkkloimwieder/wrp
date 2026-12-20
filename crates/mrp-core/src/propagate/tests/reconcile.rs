use rust_decimal::Decimal;

use super::{assert_coverage, project, requirement};
use crate::{
    ActionType, OrderType, PlanError, PlanningMethod, PlanningResult, PlanningSnapshot, SupplyRef,
    fixture::{SnapshotBuilder, day},
    graph, net, propagate, qty,
    schedule::CalendarIndex,
    validate,
};

#[test]
fn row_07_unavailable_job_leaves_its_six_pegged_units_uncovered() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let product = b.item("machine");
    let part = b.item("part");
    b.buy(&product, 10);
    b.free_stock(&product, 4);
    let job = b.work_order(&product, 6, 0, 2, Some(2));
    b.work_order_input(&job, &part, 6, 0);
    let sale = b.sale(&product, 10, 3);
    let mut snapshot = b.build();
    snapshot.policies[1].planning_method = PlanningMethod::None;

    let result = project(&snapshot)?;
    let row = requirement(&result, &sale);
    assert_coverage(row, [4, 0, 6], None, true);
    let mut total = Decimal::ZERO;
    let mut uncertain = Decimal::ZERO;
    for peg in result.pegs(row.id) {
        total = qty::checked_add(total, peg.pegged_qty)?;
        if peg.supply_uncertain {
            assert_eq!(peg.supply, job);
            uncertain = qty::checked_add(uncertain, peg.pegged_qty)?;
        }
    }
    assert_eq!(total, 10.into());
    assert_eq!(uncertain, 6.into());
    Ok(())
}

#[test]
fn row_08_blocked_allocation_prevents_replacement() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 5);
    b.free_stock(&item, 4);
    let locked = b.blocked_inventory(&item, 6);
    let sale = b.sale(&item, 10, 2);
    b.hard_allocation(&locked, &sale, 6);

    let result = project(&b.build())?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(
        result
            .actions_by_type(ActionType::BlockedAllocation)
            .count(),
        1
    );
    assert_coverage(requirement(&result, &sale), [4, 0, 6], None, true);
    Ok(())
}

#[test]
fn row_08_overdue_unreserved_purchase_is_replaced_on_day_five() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 5);
    b.free_stock(&item, 4);
    b.po(&item, 6, -1);
    let sale = b.sale(&item, 10, 2);

    let result = project(&b.build())?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, 6.into());
    assert_eq!(
        result
            .actions_by_type(ActionType::ReviewDisplacedReceipt)
            .count(),
        1
    );
    assert_coverage(requirement(&result, &sale), [4, 6, 0], Some(5), true);
    Ok(())
}

#[test]
fn row_15_engineering_hold_keeps_the_unassigned_four_at_risk() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("custom-machine");
    b.work_order(&item, 6, 0, 3, Some(3));
    let sale = b.sale(&item, 10, 5);
    let mut snapshot = b.build();
    snapshot.policies[0].requires_engineering_def = true;

    let result = project(&snapshot)?;
    assert_eq!(
        result.actions_by_type(ActionType::EngineeringHold).count(),
        1
    );
    assert_coverage(requirement(&result, &sale), [6, 0, 4], None, true);
    Ok(())
}

#[test]
fn reserved_and_split_free_stock_cover_the_sale_on_the_snapshot_date() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 4);
    b.free_stock(&item, 3);
    let reserved = b.hard_inventory(&item, 2);
    let sale = b.sale(&item, 10, 5);
    b.hard_allocation(&reserved, &sale, 2);
    let mut snapshot = b.build();
    snapshot.opening_stock.push(crate::OpeningStock {
        node: item,
        free_qty: 5.into(),
        hard_inventory: Default::default(),
    });

    let result = project(&snapshot)?;
    assert_coverage(requirement(&result, &sale), [10, 0, 0], Some(0), false);
    snapshot.opening_stock.reverse();
    assert_eq!(project(&snapshot)?, result);
    Ok(())
}

#[test]
fn late_only_coverage_uses_the_last_receipt() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 10);
    b.po(&item, 3, 3);
    b.po_release(&item, 7, 6);
    let sale = b.sale(&item, 10, 1);

    let result = project(&b.build())?;
    assert_coverage(requirement(&result, &sale), [0, 10, 0], Some(6), true);
    Ok(())
}

#[test]
fn nested_phantoms_use_the_worst_child_and_their_own_quantities() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let outer = b.item("bundle");
    let inner = b.item("kit");
    let bolt = b.item("bolt");
    let plate = b.item("plate");
    let outer_bom = b.bom(&outer);
    b.make(&outer, &outer_bom, 0);
    b.component(&outer_bom, &inner, 2);
    b.component(&outer_bom, &plate, 1);
    let inner_bom = b.bom(&inner);
    b.make(&inner, &inner_bom, 0);
    b.component(&inner_bom, &bolt, 2);
    b.sale(&outer, 3, 4);
    b.po(&bolt, 12, 2);
    b.po(&plate, 3, 3);
    let mut snapshot = b.build();
    snapshot.policies[0].phantom = true;
    snapshot.policies[1].phantom = true;
    snapshot.policies[2].planning_method = PlanningMethod::None;
    snapshot.policies[3].planning_method = PlanningMethod::None;

    let result = project(&snapshot)?;
    let [bundle, kit, ..] = result.requirements.as_slice() else {
        unreachable!("expected the bundle and its kit");
    };
    assert_eq!(bundle.node, outer);
    assert_eq!(kit.node, inner);
    assert_coverage(bundle, [3, 0, 0], Some(3), false);
    assert_coverage(kit, [6, 0, 0], Some(2), false);

    snapshot.supplies[0].available_date = Some(day(7));
    let late = project(&snapshot)?;
    assert_coverage(&late.requirements[0], [0, 3, 0], Some(7), true);
    assert_coverage(&late.requirements[1], [0, 6, 0], Some(7), true);

    // A partial shortage of bolts dominates even a late plate.
    snapshot.supplies[0].remaining_qty = 11.into();
    snapshot.supplies[1].available_date = Some(day(6));
    let short = project(&snapshot)?;
    assert_coverage(&short.requirements[0], [0, 0, 3], None, true);
    assert_coverage(&short.requirements[1], [0, 0, 6], None, true);

    snapshot.boms[0].components.reverse();
    snapshot.boms.reverse();
    snapshot.policies.reverse();
    snapshot.supplies.reverse();
    assert_eq!(project(&snapshot)?, short);
    Ok(())
}

fn corrupt_last_peg(stock: i32, needs: &[i32], amount: i32) -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.free_stock(&item, stock);
    for &need in needs {
        b.sale(&item, need, 2);
    }
    let mut snapshot = b.build();
    snapshot.policies[0].planning_method = PlanningMethod::None;
    validate(&snapshot)?;
    let calendars = CalendarIndex::new(&snapshot)?;
    let (mut result, inputs) = net::run(&snapshot, &graph::build(&snapshot)?, &calendars)?;
    let Some(peg) = result.peggings.last_mut() else {
        unreachable!("expected a stock peg to corrupt");
    };
    peg.pegged_qty = amount.into();
    propagate::run(&snapshot, &calendars, &inputs, &mut result)
}

#[test]
#[should_panic(expected = "requirement ReqId(1) has 6 pegged but requires 5")]
fn excess_assignment_names_the_requirement() {
    assert!(corrupt_last_peg(6, &[5], 6).is_ok());
}

#[test]
#[should_panic(expected = "supply AggregatedInventory")]
fn excess_assignment_names_the_supply() {
    // Each sale can take three, but the pool has only five between them.
    assert!(corrupt_last_peg(5, &[3, 3], 3).is_ok());
}

struct Generator(u32);

impl Generator {
    // Use the high byte of a reproducible linear congruential sequence.
    fn below(&mut self, bound: u8) -> u8 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0.to_be_bytes()[0] % bound
    }

    fn snapshot(&mut self) -> PlanningSnapshot {
        let mut b = SnapshotBuilder::default();
        let machine = b.item("machine");
        let motor = b.item("motor");
        let wire = b.item("wire");
        let bolt = b.item("bolt");
        let assembly = b.bom(&machine);
        b.component(&assembly, &motor, 1 + self.below(2));
        b.component(&assembly, &bolt, 1 + self.below(3));
        b.make(&machine, &assembly, u32::from(1 + self.below(4)));
        let winding = b.bom(&motor);
        b.component(&winding, &wire, 1 + self.below(2));
        b.make(&motor, &winding, u32::from(1 + self.below(3)));
        b.buy(&wire, u32::from(1 + self.below(6)));
        b.buy(&bolt, 4);

        for node in [&machine, &motor, &wire, &bolt] {
            b.free_stock(node, self.below(4));
        }
        let job = b.work_order(&machine, 1 + self.below(3), 0, 2, Some(2));
        b.work_order_input(&job, &wire, 1 + self.below(6), 0);
        b.firm_planned_order(
            &motor,
            1 + self.below(4),
            i32::from(self.below(7)),
            OrderType::Purchase,
        );
        b.po_release(&wire, 1 + self.below(8), i32::from(self.below(6)));
        b.po(&bolt, 1 + self.below(7), i32::from(self.below(8)));
        let overdue = b.po(&machine, 2, -1);
        let sale = b.sale(&machine, 5 + self.below(8), i32::from(self.below(9)));
        b.sale(&machine, 4 + self.below(7), i32::from(self.below(8)));
        b.sale(&motor, 1 + self.below(4), i32::from(self.below(5)));
        match self.below(4) {
            0 => {
                b.hard_allocation(&overdue, &sale, 2);
            }
            1 => {
                let blocked = b.blocked_inventory(&machine, 2);
                b.hard_allocation(&blocked, &sale, 2);
            }
            2 => {
                let reserved = b.hard_inventory(&machine, 1);
                b.hard_allocation(&reserved, &sale, 1);
            }
            _ => {}
        }

        let mut snapshot = b.build();
        if self.below(3) == 0 {
            snapshot.policies[2].planning_method = PlanningMethod::None;
        }
        for source in &mut snapshot.sources {
            source.min_order_qty = self.below(4).into();
            source.max_order_qty = Some((5 + self.below(6)).into());
            source.order_multiple = Some((1 + self.below(2)).into());
        }
        snapshot
    }
}

fn check_buckets(result: &PlanningResult, case: u32) -> Result<(), PlanError> {
    for row in &result.requirements {
        let mut on_time = Decimal::ZERO;
        let mut late = Decimal::ZERO;
        let mut uncertain = Decimal::ZERO;
        let mut total = Decimal::ZERO;
        let mut latest = None;
        for peg in result.pegs(row.id) {
            let amount = peg.pegged_qty;
            total = qty::checked_add(total, amount)?;
            if peg.supply_uncertain {
                uncertain = qty::checked_add(uncertain, amount)?;
                continue;
            }
            latest = latest.max(peg.effective_avail_date);
            if peg.effective_avail_date > Some(row.need_date) {
                late = qty::checked_add(late, amount)?;
            } else {
                on_time = qty::checked_add(on_time, amount)?;
            }
        }
        assert!(total <= row.required_qty, "case {case}, {row:?}");
        let missing = qty::checked_add(qty::checked_sub(row.required_qty, total)?, uncertain)?;
        assert_eq!(
            (
                row.covered_on_time_qty,
                row.covered_late_qty,
                row.uncovered_qty
            ),
            (on_time, late, missing),
            "case {case}, {row:?}"
        );
        let date = if missing.is_zero() {
            latest.or(Some(day(0)))
        } else {
            None
        };
        assert_eq!(row.projected_coverage_date, date, "case {case}, {row:?}");
        assert_eq!(
            row.at_risk,
            !missing.is_zero() || !late.is_zero(),
            "case {case}, {row:?}"
        );
    }
    Ok(())
}

fn check_supply_bounds(
    snapshot: &PlanningSnapshot,
    result: &PlanningResult,
    case: u32,
) -> Result<(), PlanError> {
    let mut pegs: Vec<_> = result.peggings.iter().collect();
    pegs.sort_by_key(|peg| &peg.supply);
    for group in pegs.chunk_by(|a, b| a.supply == b.supply) {
        let supply = &group[0].supply;
        let total = group
            .iter()
            .map(|peg| peg.pegged_qty)
            .try_fold(Decimal::ZERO, qty::checked_add)?;
        let available = match supply {
            SupplyRef::AggregatedInventory(node) => Some(
                snapshot
                    .opening_stock
                    .iter()
                    .filter(|stock| &stock.node == node)
                    .map(|stock| stock.free_qty)
                    .try_fold(Decimal::ZERO, qty::checked_add)?,
            ),
            SupplyRef::HardInventory { inventory_id } => snapshot
                .opening_stock
                .iter()
                .find_map(|stock| stock.hard_inventory.get(inventory_id).copied())
                .or_else(|| {
                    snapshot
                        .blocked_inventory
                        .iter()
                        .find(|row| &row.inventory_id == inventory_id)
                        .map(|row| row.quantity)
                }),
            SupplyRef::External { supply_type, id } => snapshot
                .supplies
                .iter()
                .find(|row| row.supply_type == *supply_type && &row.id == id)
                .map(|row| row.remaining_qty),
            SupplyRef::Planned(id) => result
                .planned_orders
                .iter()
                .find(|order| order.id == *id)
                .map(|order| order.quantity),
        };
        let Some(available) = available else {
            unreachable!("case {case}, missing supply {supply:?}");
        };
        assert!(
            total <= available,
            "case {case}, {supply:?} has {total} pegged but only {available} available"
        );
    }
    Ok(())
}

#[test]
fn seeded_snapshots_conserve_coverage_under_shuffled_rows() -> Result<(), PlanError> {
    let mut generator = Generator(0x5eed_0443);
    for case in 0..256 {
        let mut snapshot = generator.snapshot();
        let result = project(&snapshot)?;
        check_buckets(&result, case)?;
        check_supply_bounds(&snapshot, &result, case)?;

        snapshot.policies.reverse();
        snapshot.sources.rotate_left(1);
        snapshot.boms[0].components.reverse();
        snapshot.boms.reverse();
        snapshot.opening_stock.reverse();
        snapshot.supplies.rotate_right(2);
        snapshot.demands.reverse();
        assert_eq!(project(&snapshot)?, result, "shuffled case {case}");
    }
    Ok(())
}
