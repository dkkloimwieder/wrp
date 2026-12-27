//! Boundaries of the material-date rules independent of capacity placement.
use mrp_core::{
    CombineStart, MrpDates, PlanError,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal;

#[test]
fn a_group_stops_when_its_source_expires() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 2);
    b.buy(&x, 1);
    b.sale(&x, 1, 2);
    b.sale(&x, 1, 4);
    let mut s = b.build();
    s.policies[0].combine_days = 7;
    s.sources[0].expiration_date = Some(day(3));
    s.sources[1].effective_date = Some(day(4));
    s.combine_start = CombineStart::Fixed;
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 2);
    for (o, source) in result.planned_orders.iter().zip(&s.sources) {
        assert_eq!(o.item_source_id, source.id);
    }
    Ok(())
}

#[test]
fn a_real_refill_protects_the_floor_and_only_its_surplus_is_free() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 2);
    b.po(&x, 6, 5);
    b.sale(&x, 3, 1);
    let mut s = b.build();
    s.combine_start = CombineStart::FirstNeed;
    s.policies[0].safety_stock_qty = Decimal::from(5);
    s.supplies[0].mrp_dates = Some(MrpDates {
        start: day(-3),
        due: day(-1),
    });
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::TWO);
    assert_eq!(result.planned_orders[0].mrp_start_date, Some(day(-1)));
    assert_eq!(
        result
            .peggings
            .iter()
            .map(|p| p.pegged_qty)
            .sum::<Decimal>(),
        Decimal::from(3)
    );
    Ok(())
}

#[test]
fn a_rounded_refill_can_serve_the_whole_sale() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    b.sale(&x, 6, 4);
    let mut s = b.build();
    s.combine_start = CombineStart::FirstNeed;
    s.policies[0].safety_stock_qty = Decimal::from(5);
    s.sources[0].min_order_qty = Decimal::from(8);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 2);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(8));
    assert_eq!(result.peggings.len(), 1);
    assert_eq!(result.peggings[0].pegged_qty, Decimal::from(6));
    assert_eq!(
        result.peggings[0].supply,
        mrp_core::SupplyRef::Planned(result.planned_orders[0].id)
    );
    Ok(())
}

#[test]
fn buying_early_changes_only_scheduled_dates() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 2);
    b.sale(&x, 1, 10);
    let mut s = b.build();
    s.combine_start = CombineStart::FirstNeed;
    s.policies[0].order_early_days = 3;
    let result = plan(&s)?;
    let lot = &result.planned_orders[0];
    assert_eq!(lot.mrp_start_date, Some(day(8)));
    assert_eq!(lot.mrp_due_date, Some(day(10)));
    assert_eq!(lot.release_date, day(5));
    Ok(())
}

#[test]
fn a_rework_job_cannot_supply_itself() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    let job = b.work_order(&x, 5, 2, 4, Some(1));
    b.work_order_input(&job, &x, 5, 2);
    let mut s = b.build();
    s.combine_start = CombineStart::Fixed;
    let result = plan(&s)?;
    assert_eq!(result.requirements[0].uncovered_qty, Decimal::ZERO);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(5));
    Ok(())
}

#[test]
fn both_policies_use_stock_before_the_purchase() -> Result<(), PlanError> {
    use mrp_core::SafetyStockPolicy::{Hard, Soft};
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    let stock = b.free_stock(&x, 5);
    b.po(&x, 3, 6);
    b.sale(&x, 3, 2);
    let mut s = b.build();
    s.combine_start = CombineStart::Fixed;
    s.policies[0].safety_stock_qty = Decimal::from(5);
    for policy in [Soft, Hard] {
        s.policies[0].safety_stock_policy = policy;
        let result = plan(&s)?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.peggings[0].supply, stock);
        assert!(!result.peggings[0].late);
    }
    Ok(())
}

#[test]
fn stock_precedes_an_overdue_purchase() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    let stock = b.free_stock(&x, 2);
    b.po(&x, 2, -1);
    b.sale(&x, 2, 1);
    let mut s = b.build();
    s.combine_start = CombineStart::Fixed;
    assert_eq!(plan(&s)?.peggings[0].supply, stock);
    s.policies[0].safety_stock_qty = Decimal::TWO;
    s.policies[0].safety_stock_policy = mrp_core::SafetyStockPolicy::Hard;
    assert_eq!(plan(&s)?.peggings[0].supply, stock);
    Ok(())
}

#[test]
fn two_rework_jobs_cannot_close_a_circle() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    for _ in 0..2 {
        let job = b.work_order(&x, 5, 2, 4, Some(1));
        b.work_order_input(&job, &x, 5, 2);
    }
    let mut s = b.build();
    s.combine_start = CombineStart::Fixed;
    let result = plan(&s)?;
    assert!(
        result
            .requirements
            .iter()
            .all(|r| r.uncovered_qty.is_zero())
    );
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(5));
    s.demands.reverse();
    s.supplies.reverse();
    s.sources.reverse();
    assert_eq!(result, plan(&s)?);
    Ok(())
}

#[test]
fn daily_totals_ignore_input_order_and_priority_does_not_choose_stock() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("steel");
    b.buy(&x, 1);
    b.free_stock(&x, 1);
    let first = b.sale(&x, 1, 2);
    b.sale(&x, 4, 2);
    b.sale(&x, 6, 4);
    b.po(&x, 2, 3);
    b.po(&x, 3, 4);
    let mut s = b.build();
    s.combine_start = CombineStart::Fixed;
    s.demands[0].priority = 99;
    s.demands[1].priority = 1;
    let result = plan(&s)?;
    assert_eq!(result.requirements[0].demand, first);
    s.supplies.reverse();
    s.demands.rotate_left(1);
    assert_eq!(result, plan(&s)?);
    Ok(())
}

#[test]
fn tolerance_keeps_the_deficit_until_the_order_arrives() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    let po = b.po(&x, 4, 9);
    b.sale(&x, 4, 4);
    b.sale(&x, 2, 6);
    b.sale(&x, 4, 12);
    let mut s = b.build();
    s.combine_start = CombineStart::Fixed;
    s.policies[0].reschedule_in_dampener_days = 20;
    s.supplies[0].mrp_dates = Some(MrpDates {
        start: day(1),
        due: day(9),
    });
    let result = plan(&s)?;
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (o.mrp_due_date, o.quantity))
        .collect();
    assert_eq!(lots, [(Some(day(6)), 2.into()), (Some(day(12)), 4.into())]);
    assert_eq!(
        result.peggings[0].supply,
        mrp_core::SupplyRef::Planned(result.planned_orders[0].id)
    );
    assert_eq!(result.peggings[1].supply, po);
    assert!(
        result
            .actions
            .iter()
            .any(|m| m.action_type == mrp_core::ActionType::RescheduleIn
                && m.reason.contains("5 days late"))
    );
    s.supplies[0].mrp_dates = None;
    assert_eq!(plan(&s)?, result);
    s.open_order_tolerance_days = 4;
    assert_eq!(plan(&s)?.planned_orders[0].mrp_due_date, Some(day(4)));
    Ok(())
}

#[test]
fn an_earlier_finish_moves_the_peg() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    b.work_order(&x, 4, 2, 9, Some(7));
    b.sale(&x, 4, 9);
    let mut s = b.build();
    s.combine_start = CombineStart::Fixed;
    s.supplies[0].mrp_dates = Some(MrpDates {
        start: day(2),
        due: day(9),
    });
    s.supplies[0].revised_eta_date = Some(day(5));
    let r = plan(&s)?;
    assert_eq!(r.peggings[0].effective_avail_date, Some(day(5)));
    assert!(r.planned_orders.is_empty());
    Ok(())
}

#[test]
fn r6_refill_waits_for_an_earlier_purchase() -> Result<(), PlanError> {
    for (lead, expected) in [(10, vec![(25, 16)]), (3, vec![(0, 4), (25, 12)])] {
        let mut b = SnapshotBuilder::default();
        let x = b.item("steel");
        b.buy(&x, lead);
        b.po(&x, 16, 6);
        b.sale(&x, 12, 12);
        b.sale(&x, 16, 25);
        let mut s = b.build();
        s.policies[0].safety_stock_qty = Decimal::from(4);
        let result = plan(&s)?;
        assert_eq!(
            result
                .planned_orders
                .iter()
                .map(|o| (o.mrp_due_date, o.quantity))
                .collect::<Vec<_>>(),
            expected
                .into_iter()
                .map(|(d, q)| (Some(day(d)), Decimal::from(q)))
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

#[test]
fn r6_sale_waits_for_an_earlier_purchase() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("steel");
    b.buy(&x, 10);
    b.po(&x, 16, 8);
    b.sale(&x, 4, 2);
    b.sale(&x, 12, 12);
    b.sale(&x, 16, 25);
    let result = plan(&b.build())?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(16));
    assert_eq!(
        result
            .actions
            .iter()
            .filter(|a| a.action_type == mrp_core::ActionType::RescheduleIn)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn a_group_counts_open_orders_through_the_first_arrival_at_each_peak() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("steel");
    b.buy(&x, 10);
    b.sale(&x, 10, 1);
    b.sale(&x, 6, 2);
    b.po(&x, 6, 8);
    b.sale(&x, 8, 25);
    let mut s = b.build();
    s.policies[0].combine_days = 7;
    s.combine_start = CombineStart::FirstNeed;
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 2);
    assert_eq!(result.planned_orders[0].mrp_due_date, Some(day(1)));
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(10));
    assert_eq!(result.planned_orders[1].quantity, Decimal::from(8));
    Ok(())
}

#[test]
fn a_quantity_limit_does_not_turn_a_shortage_into_a_refill() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("steel");
    b.buy(&x, 1);
    b.free_stock(&x, 4);
    b.sale(&x, 8, 1);
    b.po(&x, 4, 20);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = Decimal::from(4);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(4));
    assert_eq!(
        result.planned_orders[0].trigger_type,
        mrp_core::TriggerType::MrpShortage
    );
    Ok(())
}

#[test]
fn an_on_time_purchase_with_a_later_mrp_date_needs_no_advice() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("steel");
    b.buy(&x, 1);
    b.sale(&x, 4, 2);
    b.po(&x, 4, 2);
    let mut s = b.build();
    s.supplies[0].mrp_dates = Some(MrpDates {
        start: day(5),
        due: day(6),
    });
    let result = plan(&s)?;
    assert!(result.actions.is_empty());
    Ok(())
}

#[test]
fn a_job_only_orders_the_missing_units_after_scrap() -> Result<(), PlanError> {
    for (need, stock, receipts, missing) in [
        (8, 0, &[][..], 8),
        (8, 0, &[5], 3),
        (69, 48, &[17], 4),
        (69, 48, &[8, 9], 4),
    ] {
        let mut b = SnapshotBuilder::default();
        let part = b.item("part");
        let pump = b.item("pump");
        b.buy(&part, 1);
        b.buy(&pump, 1);
        b.sale(&pump, 1, 10);
        let job = b.work_order(&pump, 1, 4, 5, Some(1));
        b.work_order_input(&job, &part, need, 4);
        if stock > 0 {
            b.free_stock(&part, stock);
        }
        for &q in receipts {
            b.po(&part, q, 9);
        }
        b.undated_po(&part, 8);
        let result = plan(&b.build())?;
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(missing));
    }
    Ok(())
}

#[test]
fn a_firm_job_keeps_its_purchase_after_the_need_day() -> Result<(), PlanError> {
    use mrp_core::{ActionType, OrderType};
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let part = b.item("part");
    b.buy(&pump, 1);
    b.buy(&part, 1);
    b.sale(&pump, 8, 10);
    let job = b.firm_planned_order(&pump, 8, 5, OrderType::Work);
    let input = b.firm_planned_order_line(&job, &part, 8, 4);
    let po = b.po(&part, 8, 9);
    let mut s = b.build();
    s.supplies[0].start_date = Some(day(4));
    for today in [1, 3, 5, 6] {
        s.snapshot_date = day(today);
        let r = plan(&s)?;
        assert!(r.planned_orders.is_empty());
        let Some(need) = r.requirement(&input) else {
            unreachable!("firm input missing")
        };
        assert_eq!(
            r.pegs(need.id).map(|p| &p.supply).collect::<Vec<_>>(),
            [&po]
        );
        assert_eq!(r.actions_by_type(ActionType::RescheduleIn).count(), 1);
    }
    Ok(())
}

#[test]
fn a_firm_purchase_only_moves_for_a_component_brought_forward_by_hours() -> Result<(), PlanError> {
    use mrp_core::{ActionType, OrderType};
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let part = b.item("part");
    b.buy(&pump, 1);
    b.buy(&part, 1);
    b.sale(&pump, 8, 10);
    let job = b.work_order(&pump, 8, 4, 5, Some(1));
    b.work_order_input(&job, &part, 8, 4);
    b.firm_planned_order(&part, 8, 7, OrderType::Purchase);
    b.po(&part, 8, 9);
    b.sale(&part, 8, 9);
    let mut s = b.build();
    for (start, messages) in [(4, 0), (8, 1)] {
        s.supplies[0].mrp_dates = Some(MrpDates {
            start: day(start),
            due: day(9),
        });
        let r = plan(&s)?;
        assert!(r.planned_orders.is_empty());
        let moves: Vec<_> = r.actions_by_type(ActionType::RescheduleIn).collect();
        assert_eq!(moves.len(), messages);
        for m in moves {
            assert_eq!(
                m.target,
                mrp_core::ActionTarget::FirmPlannedOrder(s.supplies[1].id.clone())
            );
            assert_eq!(
                (m.scheduled_date, m.suggested_date),
                (Some(day(7)), Some(day(4)))
            );
        }
    }
    Ok(())
}
