use super::*;
use mrp_core::{DemandRef, TriggerType};

fn single_center(b: SnapshotBuilder, rev: ExtKey) -> PlanningSnapshot {
    let mut s = b.build();
    s.calendars[0].workday_mask = 31;
    let mut input = CapacityInput::default();
    input.work_centers.insert(key("W"), center(16, 16 * H));
    input.routes.insert(rev, vec![op("weld", "W", 1)]);
    s.capacity = Some(input);
    s
}

fn sale(due: i32, days: u32) -> PlanningSnapshot {
    let mut s = shop(1, 20, due);
    s.sources[0].max_order_qty = None;
    s.sources[0].lead_time_days = 2;
    cap(&mut s).capacity_buffer_days = days;
    s
}

fn check_monday(r: &PlanningResult) {
    assert_dates(r, &[(2, 2, 7)]);
    assert_eq!(
        loads(r),
        [(1, "weld", day(2), 4 * H), (1, "weld", day(3), 16 * H)]
    );
    assert!(r.actions.is_empty());
}

#[test]
fn buffer_01_sale_and_release_move_work_but_keep_monday_receipt() {
    let mut s = sale(7, 0);
    let r = plan(&s).unwrap();
    assert_dates(&r, &[(3, 3, 7)]);
    assert_eq!(
        loads(&r),
        [(1, "weld", day(3), 4 * H), (1, "weld", day(4), 16 * H)]
    );
    cap(&mut s).capacity_buffer_days = 1;
    check_monday(&plan(&s).unwrap());
    s.demands[0].demand = DemandRef::SalesOrderLineRelease(key("release"));
    s.policies[0].combine_days = 0;
    check_monday(&plan(&s).unwrap());
}

#[test]
fn buffer_02_full_thursday_brings_receipt_to_friday() {
    let mut s = sale(7, 1);
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(3), 16 * H));
    let r = plan(&s).unwrap();
    assert_dates(&r, &[(1, 1, 4)]);
    assert_eq!(
        loads(&r),
        [(1, "weld", day(1), 4 * H), (1, "weld", day(2), 16 * H)]
    );
}

#[test]
fn buffer_03_use_only_days_that_fit() {
    let r = plan(&sale(2, 1)).unwrap();
    assert_dates(&r, &[(0, 0, 2)]);
    assert_eq!(
        loads(&r),
        [(1, "weld", day(0), 4 * H), (1, "weld", day(1), 16 * H)]
    );
    assert!(r.actions.is_empty());
    let partial = plan(&sale(3, 2)).unwrap();
    assert_dates(&partial, &[(0, 0, 3)]);
    assert_eq!(loads(&partial), loads(&r));
}

#[test]
fn buffer_04_forward_uses_no_buffer() {
    let r = plan(&sale(1, 1)).unwrap();
    assert_eq!(r, plan(&sale(1, 0)).unwrap());
    assert_dates(&r, &[(-3, 0, 2)]);
    assert!(r.planned_orders[0].past_due);
    assert_eq!(
        loads(&r),
        [(1, "weld", day(0), 16 * H), (1, "weld", day(1), 4 * H)]
    );
}

#[test]
fn buffer_05_only_direct_demand_moves_a_group() {
    for mixed in [false, true] {
        let mut b = SnapshotBuilder::default();
        let product = b.item("product");
        let part = b.item("part");
        let assembly = b.bom(&product);
        let fabrication = b.bom(&part);
        b.component(&assembly, &part, 1);
        b.make(&product, &assembly, 1);
        b.make(&part, &fabrication, 1);
        b.sale(&product, 16, 7);
        if mixed {
            b.sale(&part, 1, 4);
        }
        let mut s = b.build();
        s.policies[1].combine_days = 2;
        s.calendars[0].workday_mask = 31;
        let mut input = CapacityInput::default();
        for (rev, wc) in [(assembly, "A"), (fabrication, "P")] {
            input.work_centers.insert(key(wc), center(16, 16 * H));
            input.routes.insert(rev, vec![op(wc, wc, 1)]);
        }
        s.capacity = Some(input);
        cap(&mut s).capacity_buffer_days = 1;
        let r = plan(&s).unwrap();
        assert_eq!(loads(&r)[0], (1, "A", day(3), 16 * H));
        assert_eq!(
            r.requirements
                .iter()
                .find(|row| matches!(row.demand, DemandRef::PlannedWorkOrder(_)))
                .unwrap()
                .need_date,
            day(3)
        );
        if mixed {
            assert_eq!(
                &loads(&r)[1..],
                [(2, "P", day(0), H), (2, "P", day(1), 16 * H)]
            );
        } else {
            assert_eq!(loads(&r)[1], (2, "P", day(2), 16 * H));
        }
    }
}

#[test]
fn buffer_06_safety_refill_keeps_its_dates() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("item");
    let rev = b.bom(&item);
    b.make(&item, &rev, 1);
    b.sale(&item, 16, 7);
    b.free_stock(&item, 16);
    let mut s = single_center(b, rev);
    s.policies[0].safety_stock_qty = 16.into();
    let zero = plan(&s).unwrap();
    assert_eq!(
        zero.planned_orders[0].trigger_type,
        TriggerType::SafetyStockRefill
    );
    assert_dates(&zero, &[(4, 4, 7)]);
    cap(&mut s).capacity_buffer_days = 1;
    assert_eq!(zero, plan(&s).unwrap());
}

#[test]
fn buffer_09_forecast_uses_the_sale_buffer() {
    let mut s = sale(7, 1);
    s.demands[0].demand = DemandRef::Forecast(key("forecast"));
    check_monday(&plan(&s).unwrap());
}

#[test]
fn buffer_closed_site_day_and_goods_processing() {
    let mut s = sale(8, 1);
    s.calendars[0].exceptions.insert(day(4), false);
    s.policies[0].gr_processing_days = 1;
    let r = plan(&s).unwrap();
    assert_eq!(
        loads(&r),
        [(1, "weld", day(1), 4 * H), (1, "weld", day(2), 16 * H)]
    );
    let order = &r.planned_orders[0];
    assert_eq!((order.receipt_date, order.available_date), (day(7), day(8)));
}

#[test]
fn buffer_snapshot_defaults_to_zero_and_omits_zero() {
    let mut s = sale(7, 0);
    let old = serde_json::to_string(&s).unwrap();
    assert!(!old.contains("capacity_buffer_days"));
    let restored: PlanningSnapshot = serde_json::from_str(&old).unwrap();
    assert_eq!(serde_json::to_string(&restored).unwrap(), old);
    cap(&mut s).capacity_buffer_days = 1;
    assert!(
        serde_json::to_string(&s)
            .unwrap()
            .contains("\"capacity_buffer_days\":1")
    );
}

#[test]
fn buffer_source_choice_uses_the_actual_receipt() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("item");
    b.buy(&item, 1);
    let rev = b.bom(&item);
    b.make(&item, &rev, 1);
    b.sale(&item, 16, 7);
    let mut s = single_center(b, rev);
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(3), 16 * H));
    assert_eq!(
        plan(&s).unwrap().planned_orders[0].order_type,
        OrderType::Purchase
    );
    cap(&mut s).capacity_buffer_days = 1;
    let r = plan(&s).unwrap();
    assert_eq!(r.planned_orders[0].order_type, OrderType::Work);
    assert_dates(&r, &[(2, 2, 4)]);
}

#[test]
fn buffer_existing_and_firm_inputs_use_no_buffer() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("item");
    let parent = b.item("parent");
    b.buy(&parent, 1);
    let rev = b.bom(&item);
    b.make(&item, &rev, 1);
    let job = b.work_order(&parent, 1, 7, 8, Some(1));
    b.work_order_input(&job, &item, 8, 7);
    let firm = b.firm_planned_order(&parent, 1, 8, OrderType::Work);
    b.firm_planned_order_line(&firm, &item, 8, 7);
    let mut s = single_center(b, rev);
    let zero = plan(&s).unwrap();
    assert_dates(&zero, &[(4, 4, 7)]);
    cap(&mut s).capacity_buffer_days = 1;
    assert_eq!(zero, plan(&s).unwrap());
}

#[test]
fn buffer_does_not_follow_a_sale_through_a_transfer() {
    let mut b = SnapshotBuilder::default();
    let origin = b.item("item");
    let calendar = b.calendar(31);
    let site = b.site(&calendar);
    let destination = b.item_at("item", &site);
    b.transfer(&destination, &origin.site_location_id, 1);
    let rev = b.bom(&origin);
    b.make(&origin, &rev, 1);
    b.sale(&destination, 16, 8);
    let mut s = single_center(b, rev);
    let zero = plan(&s).unwrap();
    assert_eq!(loads(&zero), [(2, "weld", day(4), 16 * H)]);
    cap(&mut s).capacity_buffer_days = 1;
    assert_eq!(zero, plan(&s).unwrap());
}

#[test]
fn plan_row_limit_counts_only_the_lots_kept_after_a_buffer_retry() {
    let mut s = shop(1, 64, 4);
    s.sources[0].max_order_qty = Some(32.into());
    let expected = plan(&s).unwrap();
    // The first buffered lot leaves no room for its sibling. Retrying both
    // without the buffer fits the four days and uses exactly three rows.
    cap(&mut s).capacity_buffer_days = 1;
    s.max_plan_rows = Some(3);
    let result = plan(&s).unwrap();
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(result.planned_orders.len(), 2);
    assert_eq!(result, expected);

    s.max_plan_rows = Some(2);
    assert!(plan(&s).unwrap_err().is_plan_row_limit_exceeded());
}

#[test]
fn review_split_retries_the_whole_group_before_delaying_a_lot() {
    let mut s = shop(1, 64, 4);
    s.sources[0].max_order_qty = Some(32.into());
    let zero = plan(&s).unwrap();
    assert_eq!(dates(&zero), [day(2), day(4)]);
    assert!(zero.actions.is_empty());
    cap(&mut s).capacity_buffer_days = 1;
    let r = plan(&s).unwrap();
    assert_eq!(dates(&r), dates(&zero));
    assert!(r.actions.is_empty());
    assert_eq!(loads(&r), loads(&zero));
    assert_eq!(
        mrp_core::fixture::group_cutoffs(&s).unwrap()[&r.requirements[0].id],
        day(4)
    );

    // The second lot fits Thursday and Friday with zero buffer. Keep two on the first.
    s.demands[0].need_date = day(7);
    cap(&mut s).capacity_buffer_days = 2;
    assert_dates(&plan(&s).unwrap(), &[(1, 1, 7), (3, 3, 7)]);

    // A three-day lot cannot fit on either side of the first at two days.
    // With one day of buffer both lots fit, so do not drop straight to zero.
    let mut s = shop(1, 96, 9);
    s.sources[0].max_order_qty = Some(48.into());
    cap(&mut s).capacity_buffer_days = 2;
    let partial = plan(&s).unwrap();
    assert_dates(&partial, &[(3, 3, 9), (0, 0, 4)]);
    assert!(partial.actions.is_empty());
}

#[test]
fn review_phantom_sale_buffers_its_component() {
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let part = b.item("part");
    let kit_rev = b.bom(&kit);
    b.component(&kit_rev, &part, 1);
    b.make(&kit, &kit_rev, 0);
    let rev = b.bom(&part);
    b.make(&part, &rev, 2);
    b.sale(&kit, 20, 7);
    let mut s = single_center(b, rev);
    s.policies[0].phantom = true;
    cap(&mut s).capacity_buffer_days = 1;
    let r = plan(&s).unwrap();
    assert_eq!(r.planned_orders[0].node, part);
    check_monday(&r);
}

#[test]
fn review_later_source_must_preserve_original_need_date() {
    let mut s = shop(1, 16, 2);
    s.sources[0].max_order_qty = None;
    s.sources[0].effective_date = Some(day(3));
    cap(&mut s)
        .work_centers
        .get_mut(&key("W"))
        .unwrap()
        .dates
        .insert(day(2), CapacityDay::default());
    let zero = plan(&s).unwrap();
    assert_dates(&zero, &[(1, 1, 2)]);
    cap(&mut s).capacity_buffer_days = 1;
    let r = plan(&s).unwrap();
    assert_dates(&r, &[(1, 1, 2)]);
    assert_eq!(r, zero);
}

#[test]
fn review_poq_buffers_a_later_sale_in_the_window() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("item");
    let parent = b.item("parent");
    b.buy(&parent, 1);
    let rev = b.bom(&item);
    b.make(&item, &rev, 1);
    let job = b.work_order(&parent, 1, 7, 8, Some(1));
    b.work_order_input(&job, &item, 8, 7);
    b.sale(&item, 8, 8);
    let mut s = single_center(b, rev);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    cap(&mut s).capacity_buffer_days = 1;
    for (days, first) in [(1, 4), (2, 3)] {
        s.policies[0].period_order_days = Some(days);
        let r = plan(&s).unwrap();
        assert_eq!(r.planned_orders[0].release_date, day(first));
        assert_eq!(r.planned_orders[0].quantity, Decimal::from(8 * days));
    }

    // An existing receipt can cover the whole sale within the same window.
    let mut receipts = SnapshotBuilder::default();
    receipts.po(&item, 8, 8);
    let mut covered = s.clone();
    covered.supplies.extend(receipts.build().supplies);
    let covered = plan(&covered).unwrap();
    assert_eq!(covered.planned_orders[0].quantity, Decimal::from(8));
    assert_eq!(covered.planned_orders[0].release_date, day(4));

    // The full window misses the sale's attainable date. Once shortened,
    // the first lot covers only the existing job and loses its buffer.
    s.demands[1].quantity = 96.into();
    let shortened = plan(&s).unwrap();
    assert_eq!(shortened.planned_orders[0].quantity, Decimal::from(8));
    assert_eq!(shortened.planned_orders[0].release_date, day(4));
}
