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
fn surplus_of_a_rounded_refill_is_the_only_part_for_sales() -> Result<(), PlanError> {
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
    assert_eq!(result.peggings.len(), 2);
    assert!(
        result
            .peggings
            .iter()
            .all(|p| p.pegged_qty == Decimal::from(3))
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
