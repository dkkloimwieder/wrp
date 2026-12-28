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

#[test]
fn a_job_and_a_sale_share_the_first_receipt_in_need_order() -> Result<(), PlanError> {
    use mrp_core::ExtKey;
    for (job_day, sale_day) in [(3, 7), (7, 3), (3, 3)] {
        for kind in ["made", "bought", "in transit"] {
            let mut b = SnapshotBuilder::default();
            let part = b.item("motor");
            let pump = b.item("pump");
            b.buy(&pump, 1);
            b.buy(&part, 1);
            b.sale(&pump, 1, 10);
            let job = b.work_order(&pump, 1, job_day, 9, Some(1));
            let input = b.work_order_input(&job, &part, 4, job_day);
            let sale = b.sale(&part, 4, sale_day);
            let west = b.site(&ExtKey("daily".into()));
            let first = match kind {
                "made" => b.work_order(&part, 6, 1, 2, Some(1)),
                "bought" => b.po(&part, 6, 2),
                _ => b.transfer_in_transit("trip", &part, &west, 6, 2),
            };
            let last = b.po(&part, 2, 7);
            let result = plan(&b.build())?;
            assert!(result.planned_orders.is_empty());
            let (early, late) = if job_day <= sale_day {
                (&input, &sale)
            } else {
                (&sale, &input)
            };
            for (demand, expected) in [
                (early, vec![(&first, 4)]),
                (late, vec![(&first, 2), (&last, 2)]),
            ] {
                let Some(row) = result.requirement(demand) else {
                    unreachable!("missing demand")
                };
                let pegs = result
                    .pegs(row.id)
                    .map(|p| (&p.supply, p.pegged_qty))
                    .collect::<Vec<_>>();
                assert_eq!(
                    pegs,
                    expected
                        .into_iter()
                        .map(|(s, q)| (s, Decimal::from(q)))
                        .collect::<Vec<_>>(),
                    "{kind} {job_day} {sale_day}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn reserved_parts_leave_the_purchase_for_the_next_job() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let part = b.item("part");
    let pump = b.item("pump");
    b.buy(&part, 1);
    b.buy(&pump, 1);
    b.sale(&pump, 2, 10);
    let stock = b.hard_inventory(&part, 4);
    let po = b.po(&part, 4, 5);
    for start in [3, 5] {
        let job = b.work_order(&pump, 1, start, start + 1, Some(1));
        let line = b.work_order_input(&job, &part, 4, start);
        if start == 3 {
            b.hard_allocation(&stock, &line, 4);
        }
    }
    let result = plan(&b.build())?;
    assert!(result.planned_orders.is_empty());
    let rows = result.requirements.iter().filter(|r| r.node == part);
    let supplies = rows
        .flat_map(|r| result.pegs(r.id).map(|p| &p.supply))
        .collect::<Vec<_>>();
    assert_eq!(supplies, [&stock, &po]);
    Ok(())
}

#[test]
fn hold_reports_only_the_real_need_after_early_parts() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let part = b.item("part");
    let sale = b.sale(&part, 10, 9);
    b.free_stock(&part, 2);
    let mut s = b.build();
    s.policies[0].requires_engineering_def = true;
    let r = plan(&s)?;
    assert_eq!(r.requirements.len(), 1);
    let row = &r.requirements[0];
    assert_eq!(
        (&row.demand, row.need_date, row.required_qty),
        (&sale, day(9), 10.into())
    );
    assert!(r.planned_orders.is_empty());
    assert_eq!(row.uncovered_qty, 8.into());
    Ok(())
}

#[test]
fn a_late_purchase_is_used_until_its_sale_is_canceled() -> Result<(), PlanError> {
    use mrp_core::ActionType;
    let mut b = SnapshotBuilder::default();
    let x = b.item("wire");
    b.buy(&x, 1);
    b.sale(&x, 8, 4);
    let po = b.po(&x, 8, 14);
    let mut s = b.build();
    let r = plan(&s)?;
    assert!(r.planned_orders.is_empty());
    assert_eq!(r.peggings[0].supply, po);
    assert!(r.peggings[0].late);
    s.demands.clear();
    let r = plan(&s)?;
    assert!(r.planned_orders.is_empty());
    assert_eq!(r.actions_by_type(ActionType::Cancel).count(), 1);
    Ok(())
}
#[test]
fn a_tiny_need_has_the_same_error_with_and_without_a_phantom() -> Result<(), PlanError> {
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
        let error = plan(&s).err();
        assert!(error.is_some_and(|e| e.is_requirement_rounded_to_zero()));
    }
    Ok(())
}

#[test]
fn two_jobs_keep_their_mrp_days_when_hours_move_and_a_sale_arrives() -> Result<(), PlanError> {
    for (position, sale_day) in [2, 6, 10].into_iter().enumerate() {
        let mut b = SnapshotBuilder::default();
        let part = b.item("part");
        let pump = b.item("pump");
        b.buy(&pump, 1);
        b.buy(&part, 1);
        b.sale(&pump, 2, 14);
        let mut demands = Vec::new();
        for start in [4, 8] {
            let job = b.work_order(&pump, 1, start, start + 1, Some(1));
            demands.push(b.work_order_input(&job, &part, 4, start));
        }
        let receipts = [2, 6, 10].map(|d| b.po(&part, 4, d));
        demands.insert(position, b.sale(&part, 4, sale_day));
        let mut s = b.build();
        for (row, start) in s.supplies.iter_mut().zip([4, 8]) {
            row.mrp_dates = Some(MrpDates {
                start: day(start),
                due: day(start + 1),
            });
            row.start_date = Some(day(start - 2));
        }
        for today in [0, 1, 3] {
            s.snapshot_date = day(today);
            let r = plan(&s)?;
            assert!(r.planned_orders.is_empty());
            for (demand, receipt) in demands.iter().zip(&receipts) {
                let Some(need) = r.requirement(demand) else {
                    unreachable!("missing demand")
                };
                assert_eq!(
                    r.pegs(need.id).map(|p| &p.supply).collect::<Vec<_>>(),
                    [receipt]
                );
            }
        }
    }
    Ok(())
}

#[test]
fn surplus_and_expiring_parts_cover_the_job_before_a_later_sale() -> Result<(), PlanError> {
    for (stock, due) in [(0, 9), (2, 9), (4, 9), (0, 10), (2, 10), (4, 10)] {
        let mut b = SnapshotBuilder::default();
        let part = b.item("part");
        let pump = b.item("pump");
        b.buy(&pump, 1);
        b.buy(&part, 1);
        b.sale(&pump, 1, 12);
        let job = b.work_order(&pump, 1, 4, 5, Some(1));
        let line = b.work_order_input(&job, &part, 4, 4);
        let sale = b.sale(&part, 4, due);
        let po = b.po(&part, 4, due);
        b.free_stock(&part, 0);
        let mut s = b.build();
        if stock > 0 {
            s.opening_stock[0].expiring.insert(
                mrp_core::ExtKey("batch".into()),
                mrp_core::ExpiringStock {
                    free_qty: stock.into(),
                    last_usable_date: day(4),
                },
            );
        }
        let r = plan(&s)?;
        let Some(input) = r.requirement(&line) else {
            unreachable!("job line")
        };
        let Some(later) = r.requirement(&sale) else {
            unreachable!("later sale")
        };
        // D9 is the last receipt within tolerance. On D10 the new
        // lot covers the earlier shortage and the sale gets the PO.
        let timely = if due == 9 { stock } else { 4 };
        assert_eq!(input.covered_on_time_qty, Decimal::from(timely));
        let from_po = |id| {
            r.pegs(id)
                .filter(|p| p.supply == po)
                .map(|p| p.pegged_qty)
                .sum::<Decimal>()
        };
        assert_eq!(from_po(input.id), Decimal::from(4 - timely));
        assert_eq!(from_po(later.id), Decimal::from(timely));
        assert_eq!(
            r.planned_orders.iter().map(|o| o.quantity).sum::<Decimal>(),
            Decimal::from(4 - stock)
        );
    }
    Ok(())
}

#[test]
fn a_job_and_an_open_purchase_leave_only_the_reserve_to_buy() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let part = b.item("part");
    b.buy(&pump, 1);
    b.buy(&part, 1);
    b.sale(&pump, 8, 10);
    let job = b.work_order(&pump, 8, 4, 5, Some(1));
    b.work_order_input(&job, &part, 8, 4);
    b.po(&part, 8, 9);
    b.free_stock(&part, 0);
    let mut s = b.build();
    s.policies[1].safety_stock_qty = Decimal::TWO;
    let r = plan(&s)?;
    assert_eq!(r.planned_orders.len(), 1);
    let lot = &r.planned_orders[0];
    assert_eq!(
        (lot.quantity, lot.release_date, lot.available_date),
        (Decimal::TWO, day(0), day(1))
    );
    let mut advice = r.actions_by_type(mrp_core::ActionType::RescheduleIn);
    let Some(msg) = advice.next() else {
        unreachable!("late purchase")
    };
    assert_eq!(
        (msg.scheduled_date, msg.suggested_date),
        (Some(day(9)), Some(day(4)))
    );
    assert!(advice.next().is_none());
    // With the reserve present the PO still covers the balance. Its
    // five-day delay is reported even at a five-day dampener.
    for stock in [2, 7] {
        s.opening_stock[0].free_qty = stock.into();
        s.policies[1].safety_stock_qty = stock.into();
        s.policies[1].reschedule_in_dampener_days = 5;
        let r = plan(&s)?;
        assert!(r.planned_orders.is_empty());
        assert_eq!(
            r.actions_by_type(mrp_core::ActionType::RescheduleIn)
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn row_309_only_missing_motors_are_ordered_for_the_first_job() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let part = b.item("motor");
    let bom = b.bom(&pump);
    b.component(&bom, &part, 1);
    b.make(&pump, &bom, 1);
    b.buy(&part, 1);
    b.sale(&pump, 8, 6);
    b.sale(&pump, 8, 40);
    b.free_stock(&pump, 8);
    let job = b.work_order(&pump, 8, 4, 5, Some(1));
    let input = b.work_order_input(&job, &part, 8, 4);
    let po = b.po(&part, 8, 38);
    let mut s = b.build();
    for point in [2, 8] {
        let policy = &mut s.policies[0];
        policy.planning_method = mrp_core::PlanningMethod::Rop;
        policy.lot_sizing_rule = mrp_core::LotSizingRule::Foq;
        policy.reorder_point_qty = Some(point.into());
        policy.fixed_order_qty = Some(8.into());
        // The two later pump sales do not enter today's reorder
        // position. The job is the only demand for motors.
        for on_order in [8, 5] {
            s.supplies[1].remaining_qty = on_order.into();
            let r = plan(&s)?;
            let Some(need) = r.requirement(&input) else {
                unreachable!("job input")
            };
            assert_eq!(need.covered_late_qty, Decimal::from(on_order));
            assert!(r.pegs(need.id).any(|p| p.supply == po && p.late));
            let lots = r
                .planned_orders
                .iter()
                .map(|o| (&o.node, o.quantity, o.release_date, o.available_date))
                .collect::<Vec<_>>();
            if on_order == 8 {
                assert!(lots.is_empty());
            } else {
                assert_eq!(lots, [(&part, Decimal::from(3), day(3), day(4))]);
            }
        }
    }
    Ok(())
}

#[test]
fn the_first_shortage_uses_the_vendor_that_can_meet_it() -> Result<(), PlanError> {
    for ordered in [0, 3] {
        let mut b = SnapshotBuilder::default();
        let part = b.item("motor");
        let pump = b.item("pump");
        b.buy(&pump, 1);
        b.buy(&part, 8);
        let fast = b.buy(&part, 3);
        b.sale(&pump, 8, 10);
        let job = b.work_order(&pump, 8, 4, 5, Some(1));
        b.work_order_input(&job, &part, 8, 4);
        if ordered > 0 {
            b.po(&part, ordered, 9);
        }
        b.sale(&part, 2, 12);
        let mut s = b.build();
        s.sources[2].priority = 2;
        s.policies[0].combine_days = 7;
        let r = plan(&s)?;
        let first = &r.planned_orders[0];
        assert_eq!(r.planned_orders.len(), 2);
        assert_eq!(
            (
                &first.item_source_id,
                first.quantity,
                first.release_date,
                first.available_date
            ),
            (&fast, Decimal::from(8 - ordered), day(1), day(4))
        );
    }
    Ok(())
}

#[test]
fn a_pump_refill_only_adds_its_own_motors() -> Result<(), PlanError> {
    for (stock, safety, early, extra) in [(19, 20, false, 1), (0, 2, false, 2), (8, 8, true, 8)] {
        let mut b = SnapshotBuilder::default();
        let pump = b.item("pump");
        let motor = b.item("motor");
        let bom = b.bom(&pump);
        b.component(&bom, &motor, 1);
        b.make(&pump, &bom, 1);
        b.buy(&motor, 1);
        b.free_stock(&pump, stock);
        b.sale(&pump, 8, 10);
        if early {
            b.sale(&pump, 8, 3);
        }
        let job = b.work_order(&pump, 8, 4, 5, Some(1));
        b.work_order_input(&job, &motor, 8, 4);
        b.po(&motor, 8, 9);
        let mut s = b.build();
        s.policies[0].safety_stock_qty = safety.into();
        let r = plan(&s)?;
        for node in [&pump, &motor] {
            let ordered = r
                .planned_orders
                .iter()
                .filter(|o| &o.node == node)
                .map(|o| o.quantity)
                .sum::<Decimal>();
            assert_eq!(ordered, Decimal::from(extra));
        }
    }
    Ok(())
}

#[test]
fn the_first_jobs_surplus_does_not_move_the_next_fixed_block() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let part = b.item("motor");
    b.buy(&pump, 1);
    b.buy(&part, 1);
    b.sale(&pump, 2, 12);
    for start in [4, 6] {
        let job = b.work_order(&pump, 1, start, start + 1, Some(1));
        b.work_order_input(&job, &part, 4, start);
    }
    b.sale(&part, 8, 7);
    b.po(&part, 6, 4);
    let mut s = b.build();
    s.combine_start = CombineStart::Fixed;
    s.policies[1].combine_days = 7;
    for (minimum, expected) in [(1, [(6, 2), (7, 8)]), (4, [(6, 4), (7, 6)])] {
        s.sources[1].min_order_qty = minimum.into();
        let r = plan(&s)?;
        let lots = r
            .planned_orders
            .iter()
            .map(|o| (o.mrp_due_date, o.quantity))
            .collect::<Vec<_>>();
        assert_eq!(lots, expected.map(|(d, q)| (Some(day(d)), q.into())));
    }
    Ok(())
}
