//! Boundaries of the material-date rules independent of capacity placement.
use mrp_core::{
    CombineStart, MrpDates, Netting, PlanError,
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
    s.netting = Netting::MrpDates {
        combine_start: CombineStart::Fixed,
    };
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
    s.netting = Netting::MrpDates {
        combine_start: CombineStart::FirstNeed,
    };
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
fn soft_floor_leaves_the_first_rounded_lot_for_sales() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    b.sale(&x, 6, 4);
    let mut s = b.build();
    s.netting = Netting::MrpDates {
        combine_start: CombineStart::FirstNeed,
    };
    s.policies[0].safety_stock_qty = Decimal::from(5);
    s.sources[0].min_order_qty = Decimal::from(8);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 2);
    // A soft floor gets the remainder. Step B can use the entire first lot.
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
    s.netting = Netting::MrpDates {
        combine_start: CombineStart::FirstNeed,
    };
    s.policies[0].order_early_days = 3;
    let result = plan(&s)?;
    let lot = &result.planned_orders[0];
    assert_eq!(lot.mrp_start_date, Some(day(8)));
    assert_eq!(lot.mrp_due_date, Some(day(10)));
    assert_eq!(lot.release_date, day(5));
    Ok(())
}

const DATED: Netting = Netting::MrpDates {
    combine_start: CombineStart::Fixed,
};

#[test]
fn a_rework_job_cannot_supply_itself() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    let job = b.work_order(&x, 5, 2, 4, Some(1));
    b.work_order_input(&job, &x, 5, 2);
    let mut s = b.build();
    s.netting = DATED;
    let result = plan(&s)?;
    assert_eq!(result.requirements[0].uncovered_qty, Decimal::ZERO);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(5));
    Ok(())
}

#[test]
fn only_a_hard_floor_makes_the_sale_wait() -> Result<(), PlanError> {
    use mrp_core::SafetyStockPolicy::{Hard, Soft};
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    let stock = b.free_stock(&x, 5);
    let po = b.po(&x, 3, 6);
    b.sale(&x, 3, 2);
    let mut s = b.build();
    s.netting = DATED;
    s.policies[0].safety_stock_qty = Decimal::from(5);
    for (policy, key) in [(Soft, stock), (Hard, po)] {
        s.policies[0].safety_stock_policy = policy;
        let result = plan(&s)?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.peggings[0].supply, key);
        assert_eq!(result.peggings[0].late, policy == Hard);
    }
    Ok(())
}

#[test]
fn stock_precedes_an_overdue_purchase() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("x");
    b.buy(&x, 1);
    let stock = b.free_stock(&x, 2);
    let po = b.po(&x, 2, -1);
    b.sale(&x, 2, 1);
    let mut s = b.build();
    s.netting = DATED;
    assert_eq!(plan(&s)?.peggings[0].supply, stock);
    // Hard floor takes the first supply in rule 2. Rule 5 gets only the other one.
    s.policies[0].safety_stock_qty = Decimal::TWO;
    s.policies[0].safety_stock_policy = mrp_core::SafetyStockPolicy::Hard;
    assert_eq!(plan(&s)?.peggings[0].supply, po);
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
    s.netting = DATED;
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
    s.netting = DATED;
    s.demands[0].priority = 99;
    s.demands[1].priority = 1;
    let result = plan(&s)?;
    assert_eq!(result.requirements[0].demand, first);
    s.supplies.reverse();
    s.demands.rotate_left(1);
    assert_eq!(result, plan(&s)?);
    Ok(())
}
