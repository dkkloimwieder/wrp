//! Open orders after their receipt date.

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    ActionType, LotSizingRule, PlanError, PlanningMethod, PlanningResult, PlanningSnapshot,
    PoolNodeKey, plan,
};
use rust_decimal::Decimal;

// An item that takes three days to make. The snapshot has no other work.
fn pump() -> (SnapshotBuilder, PoolNodeKey) {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let bom = b.bom(&pump);
    b.make(&pump, &bom, 3);
    (b, pump)
}

fn new_units(result: &PlanningResult) -> Decimal {
    result.planned_orders.iter().map(|row| row.quantity).sum()
}

fn messages(result: &PlanningResult) -> Vec<(ActionType, Option<Decimal>, &str)> {
    let rows = result.actions.iter();
    rows.map(|row| (row.action_type, row.scheduled_qty, row.reason.as_str()))
        .collect()
}

// Plans the same input again on five days in a row.
fn on_five_days(
    mut snapshot: PlanningSnapshot,
    mut check: impl FnMut(i32, &PlanningResult),
) -> Result<(), PlanError> {
    for today in 0..5 {
        snapshot.snapshot_date = day(today);
        check(today, &plan(&snapshot)?);
    }
    Ok(())
}

#[test]
fn row_258_an_overdue_job_covers_its_need_on_each_later_day() -> Result<(), PlanError> {
    let (mut b, pump) = pump();
    b.sale(&pump, 5, -3);
    // The job still needs two working days.
    let job = b.work_order(&pump, 5, -9, -4, Some(2));
    on_five_days(b.build(), |today, result| {
        assert!(result.planned_orders.is_empty(), "day {today}");
        assert_eq!(result.peggings.len(), 1);
        let peg = &result.peggings[0];
        assert_eq!(peg.supply, job);
        assert_eq!(peg.effective_avail_date, Some(day(today + 2)));
        assert!(peg.late && !peg.supply_uncertain);
        // The planner still sees that the date of the job is over.
        let available = day(today + 2);
        let reason = format!(
            "Receipt job-5 for item pump is overdue. It is projected to be available on {available}."
        );
        let messages = messages(result);
        assert_eq!(
            messages[0],
            (ActionType::LateComponent, Some(5.into()), reason.as_str())
        );
        // The need was before today, so the planner should also speed up the job.
        assert_eq!(messages[1].0, ActionType::RescheduleIn);
        assert_eq!(messages.len(), 2);
    })
}

#[test]
fn row_259_only_the_missing_units_get_a_new_lot() -> Result<(), PlanError> {
    let (mut b, pump) = pump();
    b.sale(&pump, 8, -3);
    b.work_order(&pump, 5, -9, -4, Some(2));
    on_five_days(b.build(), |today, result| {
        assert_eq!(new_units(result), 3.into(), "day {today}");
    })
}

#[test]
fn row_260_an_overdue_job_without_a_need_keeps_its_message() -> Result<(), PlanError> {
    let (mut b, pump) = pump();
    b.work_order(&pump, 5, -9, -4, Some(2));
    let result = plan(&b.build())?;
    let excess: Vec<_> = result
        .actions_by_type(ActionType::ExcessWithinHorizon)
        .collect();
    assert_eq!(excess.len(), 1);
    assert_eq!(excess[0].scheduled_qty, Some(5.into()));
    assert_eq!(excess[0].scheduled_date, Some(day(-4)));
    // MRP never proposes to cancel work that is already late.
    assert_eq!(result.actions_by_type(ActionType::Cancel).count(), 0);
    Ok(())
}

#[test]
fn row_261_an_overdue_purchase_or_transfer_stays_uncertain() -> Result<(), PlanError> {
    let (mut b, pump) = pump();
    let origin = b.site(&mrp_core::ExtKey("daily".into()));
    b.sale(&pump, 5, 9);
    b.po(&pump, 5, -1);
    b.transfer_in_transit("transfer", &pump, &origin, 5, -1);
    let result = plan(&b.build())?;
    assert_eq!(new_units(&result), 5.into());
    assert_eq!(
        result
            .actions_by_type(ActionType::ReviewDisplacedReceipt)
            .count(),
        2
    );
    Ok(())
}

// A job past its date by one day and an optional sale on day 4.
fn protected(job: i32, sale: Option<i32>) -> PlanningSnapshot {
    let (mut b, pump) = pump();
    b.work_order(&pump, job, -4, -1, Some(0));
    if let Some(units) = sale {
        b.sale(&pump, units, 4);
    }
    b.build()
}

#[test]
fn row_270_an_overdue_job_for_the_safety_stock_is_no_excess() -> Result<(), PlanError> {
    for (job, sale) in [(5, None), (8, Some(3))] {
        let mut s = protected(job, sale);
        s.policies[0].safety_stock_qty = 5.into();
        let result = plan(&s)?;
        assert!(result.planned_orders.is_empty());
        assert!(
            messages(&result)
                .iter()
                .all(|row| row.0 == ActionType::LateComponent),
            "{:?}",
            messages(&result)
        );
    }
    // Four units are more than the protected quantity.
    let mut s = protected(9, None);
    s.policies[0].safety_stock_qty = 5.into();
    let result = plan(&s)?;
    let excess: Vec<_> = result
        .actions_by_type(ActionType::ExcessWithinHorizon)
        .map(|row| row.scheduled_qty)
        .collect();
    assert_eq!(excess, [Some(4.into())]);
    Ok(())
}

#[test]
fn row_273_an_overdue_job_without_a_date_still_protects_the_safety_stock() -> Result<(), PlanError>
{
    // MRP orders no refill, because it counts on the job. A purchase of five
    // units with a date protects the level first.
    for (jobs, purchase, excess) in [
        (&[5][..], false, vec![]),
        (&[9], false, vec![4]),
        (&[3, 4], false, vec![2]),
        (&[5], true, vec![5]),
    ] {
        let (mut b, pump) = pump();
        let bolt = b.item("bolt");
        for &units in jobs {
            let job = b.work_order(&pump, units, -4, -1, Some(0));
            b.work_order_input(&job, &bolt, 1, -4);
        }
        if purchase {
            b.po(&pump, 5, 2);
        }
        let mut s = b.build();
        s.policies[0].safety_stock_qty = 5.into();
        s.policies[1].planning_method = PlanningMethod::None;
        let result = plan(&s)?;
        assert!(result.planned_orders.is_empty());
        let rows: Vec<_> = result
            .actions_by_type(ActionType::ExcessWithinHorizon)
            .map(|row| row.scheduled_qty)
            .collect();
        let excess: Vec<_> = excess.into_iter().map(|qty| Some(qty.into())).collect();
        assert_eq!(rows, excess, "jobs {jobs:?}, purchase {purchase}");
    }
    Ok(())
}

#[test]
fn row_270_an_overdue_job_for_the_reorder_level_is_no_excess() -> Result<(), PlanError> {
    let mut s = protected(8, None);
    let policy = &mut s.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(5.into());
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(8.into());
    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(
        result
            .actions_by_type(ActionType::ExcessWithinHorizon)
            .count(),
        0
    );
    Ok(())
}

#[test]
fn row_272_a_missing_part_does_not_hide_that_the_job_is_overdue() -> Result<(), PlanError> {
    let (mut b, pump) = pump();
    let bolt = b.item("bolt");
    b.sale(&pump, 5, 0);
    let job = b.work_order(&pump, 5, -6, -4, Some(2));
    b.work_order_input(&job, &bolt, 5, -6);
    let mut s = b.build();
    s.policies[1].planning_method = PlanningMethod::None;
    let result = plan(&s)?;
    let late: Vec<_> = result
        .actions_by_type(ActionType::LateComponent)
        .map(|row| (row.suggested_date, row.reason.as_str()))
        .collect();
    let [(None, reason)] = late[..] else {
        unreachable!("one message without a date, got {late:?}");
    };
    assert!(reason.starts_with("Receipt job-"), "{reason}");
    assert!(
        reason
            .ends_with("for item pump is overdue. An input prevents a reliable availability date."),
        "{reason}"
    );
    Ok(())
}
