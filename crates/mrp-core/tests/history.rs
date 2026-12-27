//! Values that a later plan needs, and the first need of each lot.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    EarlyPart, ExtKey, LotSizingRule, OpenPart, PastGroup, PastOrder, PlanError, PlanHistory,
    PlannedOrderId, PlanningSnapshot, SupplyRef, SupplyType, TriggerType, plan_compact,
};
use rust_decimal::Decimal;

/// Sales on days 10 and 13 in one lot, one sale on day 30, and a refill without a need.
fn purchases() -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let motor = b.item("motor");
    let bolt = b.item("bolt");
    b.buy(&motor, 2);
    b.buy(&bolt, 2);
    for due in [10, 13, 30] {
        b.sale(&motor, 5, due);
    }
    let mut s = b.build();
    s.policies[0].combine_days = 7;
    s.policies[1].safety_stock_qty = Decimal::TEN;
    s
}

#[test]
fn first_needs_have_the_earliest_need_of_each_pegged_lot() -> Result<(), PlanError> {
    let s = purchases();
    let result = plan_compact(&s)?;
    let needs = result.first_needs();
    let mut found: Vec<_> = result
        .planned_orders()
        .map(|lot| {
            let item = lot.node.item_id.0.clone();
            (item, lot.quantity, needs.get(&lot.id).copied())
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            ("bolt".to_owned(), Decimal::TEN, None),
            ("motor".to_owned(), Decimal::from(5), Some(day(30))),
            ("motor".to_owned(), Decimal::TEN, Some(day(10))),
        ]
    );
    Ok(())
}

#[test]
fn only_a_history_asks_for_the_origins() -> Result<(), PlanError> {
    let mut s = purchases();
    let without = plan_compact(&s)?;
    let first = PlannedOrderId(1);
    assert_eq!(without.lot_origin(first), None);
    assert_eq!(without.lot_group_id(first), None);
    let without = without.into_owned();

    s.history = Some(PlanHistory::default());
    let with = plan_compact(&s)?;
    assert!(with.lot_origin(first).is_some());
    assert!(with.lot_group_id(first).is_some());
    // An empty history does not change the plan.
    assert_eq!(with.into_owned(), without);
    Ok(())
}

#[test]
fn with_a_history_a_very_small_need_is_one_millionth() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let [pump, kit, grease] = ["pump", "kit", "grease"].map(|name| b.item(name));
    for (item, part) in [(&pump, &kit), (&kit, &grease)] {
        let bom = b.bom(item);
        b.component(&bom, part, Decimal::new(1, 3));
        b.make(item, &bom, 1);
    }
    b.buy(&grease, 1);
    // 0.02 kg need 0.00002 kits and 0.00000002 kg of grease.
    b.sale(&pump, Decimal::new(2, 2), 9);
    let mut s = b.build();
    for phantom in [false, true] {
        s.policies[1].phantom = phantom;
        s.history = None;
        let error = plan_compact(&s).expect_err("a run on the database refuses the need");
        assert!(error.is_requirement_rounded_to_zero());

        s.history = Some(PlanHistory::default());
        let result = plan_compact(&s)?.into_owned();
        let bought: Vec<_> = result.planned_orders_for_node(&grease).collect();
        assert_eq!(bought.len(), 1);
        assert_eq!(bought[0].quantity, Decimal::new(1, 6));
    }
    Ok(())
}

#[test]
fn lots_with_one_group_number_belong_together() -> Result<(), PlanError> {
    let mut s = purchases();
    s.sources[0].max_order_qty = Some(Decimal::from(4));
    s.history = Some(PlanHistory::default());
    let result = plan_compact(&s)?;
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for lot in result.planned_orders() {
        let origin = result
            .lot_origin(lot.id)
            .expect("the snapshot has a history");
        let id = result
            .lot_group_id(lot.id)
            .expect("the snapshot has a history");
        assert_eq!(origin.group.trigger_type, lot.trigger_type);
        assert!(origin.plan_release <= origin.plan_date);
        assert!(origin.group.end > Some(origin.group.first_day));
        let key = (lot.node.clone(), origin.group);
        groups.entry(id).or_default().push((key, origin.number));
    }
    // Ten motors, five motors and the refill of the bolts.
    let sizes: Vec<_> = groups.values().map(Vec::len).collect();
    assert_eq!(sizes, [1, 3, 2]);
    let mut keys = BTreeSet::new();
    for rows in groups.values() {
        assert!(keys.insert(&rows[0].0), "two groups have the same key");
        assert!(rows.iter().all(|row| row.0 == rows[0].0));
        let numbers: Vec<_> = rows.iter().map(|row| row.1).collect();
        assert_eq!(numbers, (1..).take(rows.len()).collect::<Vec<u32>>());
    }
    Ok(())
}

#[test]
fn only_a_period_group_has_no_end() -> Result<(), PlanError> {
    let mut s = purchases();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(10);
    s.history = Some(PlanHistory::default());
    let result = plan_compact(&s)?;
    for lot in result.planned_orders() {
        let origin = result
            .lot_origin(lot.id)
            .expect("the snapshot has a history");
        assert_eq!(origin.group.end.is_none(), lot.node.item_id.0 == "motor");
    }
    Ok(())
}

#[test]
fn a_wrong_history_is_an_error() -> Result<(), PlanError> {
    let mut s = purchases();
    s.history = Some(PlanHistory::default());
    let result = plan_compact(&s)?;
    let first = PlannedOrderId(1);
    let origin = result
        .lot_origin(first)
        .expect("the snapshot has a history")
        .clone();
    let order = PastOrder {
        supply: SupplyRef::External {
            supply_type: SupplyType::PurchaseOrderLine,
            id: ExtKey("closed".into()),
        },
        node: result.planned_order_at(0).node.clone(),
        release_date: origin.plan_release,
        origin,
        open_parts: Vec::new(),
        early_units: Decimal::ONE,
        early_parts: Vec::new(),
    };
    drop(result);
    let part = EarlyPart {
        node: order.node.clone(),
        line_path: Vec::new(),
        quantity: Decimal::ZERO,
    };
    let mut wrong = vec![
        vec![order.clone(); 2],
        vec![order.clone()],
        vec![order.clone()],
    ];
    wrong[1][0].early_units = Decimal::NEGATIVE_ONE;
    wrong[2][0].early_parts.push(part);
    wrong.push(vec![order.clone()]);
    wrong[3][0].origin.number = 0;
    for orders in wrong {
        s.history = Some(PlanHistory {
            orders,
            ..PlanHistory::default()
        });
        assert!(plan_compact(&s).is_err(), "{:?}", s.history);
    }
    s.history = Some(PlanHistory {
        orders: vec![order],
        ..PlanHistory::default()
    });
    plan_compact(&s)?;
    Ok(())
}

#[test]
fn snapshot_json_contains_the_new_fields_only_if_they_have_a_value()
-> Result<(), Box<dyn std::error::Error>> {
    let mut b = SnapshotBuilder::default();
    let motor = b.item("motor");
    b.buy(&motor, 2);
    b.sale(&motor, 5, 10);
    let purchase = b.po(&motor, 5, 12);
    let mut s = b.build();
    let text = serde_json::to_string(&s)?;
    assert!(!text.contains("history") && !text.contains("wanted_date"));
    assert_eq!(serde_json::from_str::<PlanningSnapshot>(&text)?, s);

    s.history = Some(PlanHistory::default());
    s.demands.push(s.demands[0].clone());
    s.demands[1].demand = mrp_core::DemandRef::SalesOrderLine(ExtKey("second".into()));
    let result = plan_compact(&s)?;
    let origin = result
        .lot_origin(PlannedOrderId(1))
        .expect("one lot is planned")
        .clone();
    assert_eq!(origin.group.trigger_type, TriggerType::MrpShortage);
    drop(result);
    s.supplies[0].wanted_date = Some(day(10));
    s.history = Some(PlanHistory {
        groups: vec![PastGroup {
            node: motor.clone(),
            group: origin.group,
        }],
        orders: vec![PastOrder {
            supply: purchase,
            node: motor.clone(),
            release_date: origin.plan_release,
            origin,
            open_parts: vec![OpenPart {
                demand: s.demands[1].demand.clone(),
                line_path: vec!["10".into()],
            }],
            early_units: Decimal::TWO,
            early_parts: vec![EarlyPart {
                node: motor,
                line_path: vec!["10".into(), "20".into()],
                quantity: Decimal::ONE,
            }],
        }],
    });
    let text = serde_json::to_string(&s)?;
    assert_eq!(serde_json::from_str::<PlanningSnapshot>(&text)?, s);
    Ok(())
}

/// The first need misses a unit, and its order comes between the two needs of the group.
#[test]
fn a_late_order_of_a_group_stays_with_the_need_that_misses_it() -> Result<(), PlanError> {
    // The plan expects the order on day 4. The purchase can also come earlier or later.
    for date in 2..=7 {
        let mut b = SnapshotBuilder::default();
        let motor = b.item("motor");
        b.buy(&motor, 4);
        b.sale(&motor, 1, -3);
        b.sale(&motor, 4, 6);
        let missing = b.po(&motor, 1, date);
        let second = b.po(&motor, 4, 6);
        let mut s = b.build();
        let mut open = std::mem::take(&mut s.supplies);
        // The second need had an own order. Later, both needs are in one group.
        let mut history = PlanHistory::default();
        for (supply, combine_days, quantity) in [(second, 1, 4), (missing, 10, 1)] {
            s.policies[0].combine_days = combine_days;
            s.history = Some(history.clone());
            let result = plan_compact(&s)?;
            let lot = result
                .planned_orders()
                .find(|lot| lot.quantity == Decimal::from(quantity))
                .expect("the plan makes this order");
            let origin = result
                .lot_origin(lot.id)
                .expect("the snapshot has a history")
                .clone();
            drop(result);
            history.groups.push(PastGroup {
                node: motor.clone(),
                group: origin.group,
            });
            history.orders.push(PastOrder {
                supply,
                node: motor.clone(),
                release_date: origin.plan_release,
                origin,
                open_parts: Vec::new(),
                early_units: Decimal::ZERO,
                early_parts: Vec::new(),
            });
            s.supplies.extend(open.pop());
        }
        s.history = Some(history);
        let new = plan_compact(&s)?.planned_orders().count();
        assert_eq!(new, 0, "day {date}");
    }
    Ok(())
}
