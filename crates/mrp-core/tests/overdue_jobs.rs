//! Open orders after their receipt date.

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{ActionType, PlanError, PlanningResult, PlanningSnapshot, PoolNodeKey, plan};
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
