//! Section 5, row 16. Replay the same business inputs before persistence assigns IDs.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::{
    ActionTarget, ActionType, DemandRef, ExtKey, LotSizingRule, OrderType, PeggingType, PlanError,
    PlanningMethod, PlanningResult, PlanningSnapshot, PoolNodeKey, SupplyRef,
    fixture::{SnapshotBuilder, day, normalize},
    plan,
};

fn pump_snapshot() -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let weekdays = b.calendar(0b001_1111);
    let origin = b.site(&weekdays);
    let mut pump = b.item("pump");
    pump.demand_pool_id = ExtKey("project".into());
    let motor = b.item("motor");
    let project_motor = PoolNodeKey {
        demand_pool_id: pump.demand_pool_id.clone(),
        ..motor.clone()
    };
    let rotor = b.item("rotor");
    let remote_rotor = b.item_at("rotor", &origin);
    let bearing = b.item("bearing");
    let kit = b.item("seal-kit");
    let seal = b.item("seal");
    let bolt = b.item("bolt");
    let panel = b.item("custom-panel");

    let assembly = b.bom(&pump);
    b.component(&assembly, &motor, 1);
    b.component(&assembly, &kit, 1);
    let pump_route = b.make(&pump, &assembly, 2);

    let drive = b.bom(&motor);
    b.component(&drive, &rotor, 1);
    b.component(&drive, &bearing, 2);
    b.make(&motor, &drive, 2);
    b.transfer(&rotor, &origin, 2);
    b.buy(&remote_rotor, 4);
    b.buy(&bearing, 3);

    let seals = b.bom(&kit);
    b.component(&seals, &seal, 1);
    b.component(&seals, &bolt, 4);
    b.make(&kit, &seals, 0);
    let seal_route = b.buy(&seal, 4);
    b.buy(&bolt, 1);

    // Two customers tie on date and priority. Two POs tie on availability.
    // After the POs and existing job, eight pumps remain to split at five.
    b.sale(&pump, 2, 9);
    b.sale(&pump, 11, 9);
    b.po(&pump, 1, 3);
    b.po(&pump, 2, 3);
    let job = b.work_order(&pump, 2, 1, 4, Some(2));
    b.work_order_input(&job, &project_motor, 2, 1);
    b.work_order_input(&job, &kit, 2, 1);

    // The project cannot draw on surplus common motors. The phantom kit
    // uses common stock, including one new lot of ten seals across all jobs.
    b.free_stock(&motor, 12);
    b.sale(&motor, 2, 5);
    b.free_stock(&project_motor, 1);
    b.free_stock(&bolt, 8);
    b.undated_po(&seal, 10);

    // Two reserved panels are usable, two await inspection and two need engineering.
    let custom = b.sale(&panel, 6, 7);
    for _ in 0..2 {
        let reserved = b.hard_inventory(&panel, 1);
        let blocked = b.blocked_inventory(&panel, 1);
        b.hard_allocation(&reserved, &custom, 1);
        b.hard_allocation(&blocked, &custom, 1);
    }

    let mut snapshot = b.build();
    snapshot.calendars[0].exceptions = [(day(2), false), (day(8), false)].into();
    snapshot.calendars[1].exceptions = [(day(1), false), (day(5), true)].into();
    for policy in &mut snapshot.policies {
        policy.phantom = policy.item_id == kit.item_id;
        policy.pool_isolated = policy.item_id == motor.item_id;
        policy.requires_engineering_def = policy.item_id == panel.item_id;
    }
    for source in &mut snapshot.sources {
        if source.id == pump_route {
            source.max_order_qty = Some(5.into());
        } else if source.id == seal_route {
            source.min_order_qty = 10.into();
        }
    }
    snapshot
}

struct Generator(u64);

impl Generator {
    // Fisher-Yates using the high bits of a seeded linear congruential sequence.
    fn shuffle<T>(&mut self, rows: &mut [T]) {
        for i in (1..rows.len()).rev() {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let [a, b, ..] = self.0.to_be_bytes();
            let j = usize::from(u16::from_be_bytes([a, b])) % (i + 1);
            rows.swap(i, j);
        }
    }

    // Ordered maps expose only key order, so vary the order of insertion.
    fn reinsert<K: Ord, V>(&mut self, map: &mut BTreeMap<K, V>) {
        let mut entries: Vec<_> = std::mem::take(map).into_iter().collect();
        self.shuffle(&mut entries);
        map.extend(entries);
    }

    fn shuffle_snapshot(&mut self, snapshot: &mut PlanningSnapshot) {
        self.shuffle(&mut snapshot.sites);
        self.shuffle(&mut snapshot.calendars);
        for calendar in &mut snapshot.calendars {
            self.reinsert(&mut calendar.exceptions);
        }
        self.shuffle(&mut snapshot.policies);
        self.shuffle(&mut snapshot.sources);
        self.shuffle(&mut snapshot.boms);
        for revision in &mut snapshot.boms {
            self.shuffle(&mut revision.components);
        }
        self.shuffle(&mut snapshot.opening_stock);
        for stock in &mut snapshot.opening_stock {
            self.reinsert(&mut stock.hard_inventory);
        }
        self.shuffle(&mut snapshot.blocked_inventory);
        self.shuffle(&mut snapshot.supplies);
        self.shuffle(&mut snapshot.demands);
        self.shuffle(&mut snapshot.hard_allocations);
    }
}

fn assert_scenario(result: &PlanningResult) {
    let orders = &result.planned_orders;
    for order_type in [OrderType::Work, OrderType::Purchase, OrderType::Transfer] {
        assert!(
            orders.iter().any(|o| o.order_type == order_type),
            "missing {order_type:?}"
        );
    }
    assert!(
        orders
            .iter()
            .any(|o| o.node.item_id.0 == "pump" && o.split_index == 2)
    );

    let kits: Vec<_> = result
        .requirements
        .iter()
        .filter(|r| r.node.item_id.0 == "seal-kit")
        .collect();
    assert_eq!(
        kits.len(),
        3,
        "one kit requirement per existing or planned job"
    );
    for kit in kits {
        let leaves: BTreeSet<_> = result
            .requirements
            .iter()
            .filter(|r| r.parent_requirement_id == Some(kit.id))
            .map(|r| r.node.item_id.0.as_str())
            .collect();
        assert_eq!(leaves, BTreeSet::from(["bolt", "seal"]));
    }

    let seals: Vec<_> = orders
        .iter()
        .filter(|o| o.node.item_id.0 == "seal")
        .collect();
    assert_eq!(seals.len(), 1);
    let lot = seals[0];
    assert_eq!(lot.quantity, 10.into());
    let consumers: BTreeSet<_> = result
        .peggings
        .iter()
        .filter(|p| p.supply == SupplyRef::Planned(lot.id))
        .map(|p| p.requirement_id)
        .collect();
    assert_eq!(
        consumers.len(),
        3,
        "all three seal needs reuse the minimum lot"
    );

    for pegging_type in [PeggingType::Hard, PeggingType::Soft] {
        assert!(
            result
                .peggings
                .iter()
                .any(|p| p.pegging_type == pegging_type),
            "missing {pegging_type:?} peg"
        );
    }
    for code in [
        ActionType::BlockedAllocation,
        ActionType::EngineeringHold,
        ActionType::PastDueRelease,
        ActionType::ReviewDisplacedReceipt,
        ActionType::LateComponent,
    ] {
        assert!(
            result.actions_by_type(code).next().is_some(),
            "missing {code:?}"
        );
    }
}

/// Shuffled input rows with ties, a split lot, a phantom and two customers.
#[test]
fn row_16_shuffled_rows_give_identical_results() -> Result<(), Box<dyn std::error::Error>> {
    let original = pump_snapshot();
    let expected = plan(&original)?;
    assert_scenario(&expected);
    let normalized = normalize(&expected);
    let json = serde_json::to_vec(&expected)?;

    let mut changed = 0;
    for seed in 0..100 {
        let mut shuffled = original.clone();
        Generator(seed).shuffle_snapshot(&mut shuffled);
        if shuffled != original {
            changed += 1;
        }
        let compact = mrp_core::plan_compact(&shuffled)?;
        assert_eq!(serde_json::to_vec(&compact)?, json, "JSON for seed {seed}");
        let actual = compact.into_owned();
        assert_eq!(actual, expected, "exact result for seed {seed}");
        assert_eq!(
            normalize(&actual),
            normalized,
            "business result for seed {seed}"
        );
    }
    assert!(changed >= 90, "only {changed} shuffles changed the input");
    Ok(())
}

#[test]
fn snapshot_json_round_trip_preserves_the_plan() -> Result<(), Box<dyn std::error::Error>> {
    let original = pump_snapshot();
    let encoded = serde_json::to_vec(&original)?;
    let replay: PlanningSnapshot = serde_json::from_slice(&encoded)?;
    assert_eq!(replay, original);
    assert_eq!(plan(&replay)?, plan(&original)?);
    Ok(())
}

#[test]
fn row_16_business_keys_break_ties_between_sales_and_early_receipts() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let bom = b.bom(&pump);
    b.make(&pump, &bom, 4);
    b.sale(&pump, 2, 2);
    b.sale(&pump, 11, 2);
    b.po(&pump, 1, 1);
    b.po(&pump, 2, 1);
    let mut original = b.build();
    original.sources[0].max_order_qty = Some(5.into());
    original.demands[0].durable_key = "sale-a".into();
    original.demands[1].durable_key = "sale-b".into();
    original.supplies[0].durable_key = "po-a".into();
    original.supplies[1].durable_key = "po-b".into();

    let mut reversed = original.clone();
    for (i, id) in ["z", "a"].into_iter().enumerate() {
        reversed.demands[i].demand = DemandRef::SalesOrderLine(ExtKey(format!("sale-{id}")));
        reversed.supplies[i].id = ExtKey(format!("po-{id}"));
    }

    // Retain which customer got which receipt when removing database identities.
    let business_view = |snapshot: &PlanningSnapshot| -> Result<_, PlanError> {
        let mut result = plan(snapshot)?;
        for need in &mut result.requirements {
            let Some(sale) = snapshot.demands.iter().find(|d| d.demand == need.demand) else {
                unreachable!("only sales generate requirements in this fixture");
            };
            need.demand = DemandRef::SalesOrderLine(ExtKey(sale.durable_key.clone()));
        }
        let purchase_key = |id: &ExtKey| {
            let Some(po) = snapshot.supplies.iter().find(|s| s.id == *id) else {
                unreachable!("external receipt must identify a purchase line");
            };
            ExtKey(po.durable_key.clone())
        };
        for peg in &mut result.peggings {
            if let SupplyRef::External { id, .. } = &mut peg.supply {
                *id = purchase_key(id);
            }
        }
        for message in &mut result.actions {
            if let ActionTarget::PurchaseOrderLine(id) = &mut message.target {
                *id = purchase_key(id);
            }
        }
        Ok(normalize(&result))
    };
    assert_eq!(business_view(&original)?, business_view(&reversed)?);
    Ok(())
}

#[test]
fn row_16_rop_assemblies_compete_for_stock_by_lot_sequence() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let part = b.item("C");
    let stock = b.free_stock(&part, 1);
    for name in ["A", "B"] {
        let assembly = b.item(name);
        let bom = b.bom(&assembly);
        b.component(&bom, &part, 1);
        b.make(&assembly, &bom, 0);
    }
    let mut snapshot = b.build();
    snapshot.policies[0].planning_method = PlanningMethod::None;
    for policy in &mut snapshot.policies[1..] {
        policy.planning_method = PlanningMethod::Rop;
        policy.lot_sizing_rule = LotSizingRule::Foq;
        policy.fixed_order_qty = Some(1.into());
        policy.reorder_point_qty = Some(0.into());
    }
    // Keep the business numbers and BOMs fixed while reversing the reference IDs.
    for ids in [["id-1", "id-2"], ["id-2", "id-1"]] {
        for (i, id) in ids.into_iter().enumerate() {
            snapshot.policies[i + 1].item_id = ExtKey(id.into());
            snapshot.sources[i].item_id = ExtKey(id.into());
        }
        let result = plan(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 2);
        assert_eq!(result.peggings.len(), 1);
        let peg = &result.peggings[0];
        assert_eq!(peg.supply, stock);
        let first = &result.planned_orders[0];
        let Some(input) = result.requirement(&DemandRef::PlannedWorkOrder(first.id)) else {
            unreachable!("the first assembly needs one C");
        };
        assert_eq!(peg.requirement_id, input.id);
    }
    Ok(())
}

#[test]
fn row_16_shared_phantom_leaves_follow_lot_sequence_across_parent_nodes() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let bolt = b.item("bolt");
    let kit_bom = b.bom(&kit);
    b.component(&kit_bom, &bolt, 1);
    b.make(&kit, &kit_bom, 1);
    b.buy(&bolt, 2);
    let stock = b.free_stock(&bolt, 1);
    for name in ["assembly-a", "assembly-b"] {
        let assembly = b.item(name);
        let bom = b.bom(&assembly);
        b.component(&bom, &kit, 1);
        b.make(&assembly, &bom, 1);
        b.sale(&assembly, 1, 1);
    }
    let mut snapshot = b.build();
    snapshot.policies[0].phantom = true;
    snapshot.demands[0].durable_key = "sale-b".into();
    snapshot.demands[1].durable_key = "sale-a".into();

    // The first lot gets the only bolt even though its sale sorts last.
    let result = plan(&snapshot)?;
    let winner = result
        .planned_orders
        .iter()
        .find(|p| p.node.item_id.0 == "assembly-a");
    assert!(
        winner.is_some_and(|order| result.requirements.iter().any(|r| r.node == bolt
            && r.parent_requirement_id.is_some()
            && r.demand == DemandRef::PlannedWorkOrder(order.id)
            && result.pegs(r.id).any(|peg| peg.supply == stock)))
    );
    Ok(())
}
