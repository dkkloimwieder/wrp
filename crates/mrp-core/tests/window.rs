//! Sales and forecasts that belong to one calculation horizon.

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{DemandOccurrence, DemandRef, PlanningSnapshot, window};
use rust_decimal::Decimal;

// Three days back and two days forward at every item.
fn build(add: impl FnOnce(&mut SnapshotBuilder)) -> PlanningSnapshot {
    let mut f = SnapshotBuilder::default();
    add(&mut f);
    let mut snapshot = f.build();
    for policy in &mut snapshot.policies {
        policy.forecast_consume_back_days = 3;
        policy.forecast_consume_fwd_days = 2;
    }
    snapshot
}

fn ship(snapshot: &mut PlanningSnapshot, sale: &DemandRef, quantity: Decimal) {
    let Some(row) = snapshot.demands.iter_mut().find(|d| d.demand == *sale) else {
        unreachable!("the fixture must add sale {sale:?}")
    };
    row.quantity -= quantity;
    row.fulfilled_qty += quantity;
}

fn demands(snapshot: &PlanningSnapshot, horizon: i32) -> Vec<DemandOccurrence> {
    let (forecasts, sales): (Vec<_>, Vec<_>) = snapshot
        .demands
        .iter()
        .cloned()
        .partition(|d| matches!(d.demand, DemandRef::Forecast(_)));
    window::demands(&sales, &forecasts, &snapshot.policies, day(horizon))
}

fn refs(rows: &[DemandOccurrence]) -> Vec<&DemandRef> {
    rows.iter().map(|d| &d.demand).collect()
}

#[test]
fn a_later_sale_stays_only_near_the_horizon_of_an_item_with_a_forecast() {
    let mut kept = Vec::new();
    let snapshot = build(|f| {
        let gear = f.item("gear");
        let bolt = f.item("bolt");
        let nut = f.item("nut");
        kept.push(f.sale(&gear, 1, 10));
        kept.push(f.sale(&bolt, 1, 10));
        // An old bucket is enough, even when no sale can use it.
        kept.push(f.forecast(&gear, 1, -90));
        kept.push(f.sale(&gear, 1, 13));
        f.sale(&gear, 1, 14);
        f.sale(&bolt, 1, 11);
        // The first bucket of this item lies after the horizon.
        kept.push(f.forecast(&nut, 1, 11));
        f.sale(&nut, 1, 11);
    });
    let rows = demands(&snapshot, 10);
    // Sales through the horizon come first, then forecasts, then later sales.
    let expected = [&kept[0], &kept[1], &kept[2], &kept[4], &kept[3]];
    assert_eq!(refs(&rows), expected);
}

#[test]
fn a_bucket_stays_through_the_horizon_and_the_days_back() {
    let mut kept = Vec::new();
    let mut snapshot = build(|f| {
        let gear = f.item("gear");
        kept.push(f.forecast(&gear, 1, -400));
        kept.push(f.forecast(&gear, 1, 10));
        kept.push(f.forecast(&gear, 1, 13));
        f.forecast(&gear, 1, 14);
        f.forecast(&gear, 0, 9);
    });
    assert_eq!(
        refs(&demands(&snapshot, 10)),
        kept.iter().collect::<Vec<_>>()
    );
    // Without a policy there are no days back. The plan reports the missing policy.
    snapshot.policies.clear();
    assert_eq!(refs(&demands(&snapshot, 10)), [&kept[0], &kept[1]]);
}

#[test]
fn a_shipped_sale_stays_while_a_bucket_lies_in_its_window() {
    for (bucket, stays) in [(1, false), (2, true), (5, true), (7, true), (8, false)] {
        let mut sale = None;
        let mut snapshot = build(|f| {
            let gear = f.item("gear");
            sale = Some(f.sale(&gear, 4, 5));
            f.forecast(&gear, 1, bucket);
        });
        let sale = sale.expect("one sale");
        ship(&mut snapshot, &sale, 4.into());
        let rows = demands(&snapshot, 10);
        let shipped = rows.iter().find(|d| d.demand == sale);
        assert_eq!(shipped.is_some(), stays, "bucket on day {bucket}");
        if let Some(row) = shipped {
            assert_eq!((row.quantity, row.fulfilled_qty), (0.into(), 4.into()));
        }
    }
}

#[test]
fn a_partly_shipped_sale_keeps_its_open_units_without_a_bucket() {
    let mut sale = None;
    let mut snapshot = build(|f| {
        let gear = f.item("gear");
        let bolt = f.item("bolt");
        sale = Some(f.sale(&gear, 4, 5));
        // A zero bucket and the bucket of another item do not count.
        f.forecast(&gear, 0, 5);
        f.forecast(&bolt, 9, 5);
    });
    let sale = sale.expect("one sale");
    ship(&mut snapshot, &sale, 1.into());
    let rows = demands(&snapshot, 10);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].demand, sale);
    assert_eq!(
        (rows[0].quantity, rows[0].fulfilled_qty),
        (3.into(), 0.into())
    );
}

#[test]
fn a_sale_of_another_pool_never_uses_the_forecast() {
    let mut snapshot = build(|f| {
        let gear = f.item("gear");
        f.forecast(&gear, 1, 5);
        let mut project = gear.clone();
        project.demand_pool_id.0 = "project".into();
        f.sale(&project, 4, 5);
        f.sale(&project, 4, 11);
    });
    for row in &mut snapshot.demands[1..] {
        row.quantity = Decimal::ZERO;
        row.fulfilled_qty = 4.into();
    }
    assert_eq!(demands(&snapshot, 10).len(), 1);
}
