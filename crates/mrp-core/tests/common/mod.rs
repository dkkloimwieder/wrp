use mrp_core::{ActionType, PlanError, PlanningResult, PlanningSnapshot};
use rust_decimal::Decimal;

/// Check quantity advice against every other message for the same receipt (case 24).
#[track_caller]
pub fn plan_with_receipt_checks(snapshot: &PlanningSnapshot) -> Result<PlanningResult, PlanError> {
    let result = mrp_core::plan(snapshot)?;
    for message in &result.actions {
        let mut same_receipt = result
            .actions
            .iter()
            .filter(|other| other.target == message.target);
        match message.action_type {
            ActionType::Cancel => assert_eq!(same_receipt.count(), 1, "{message:?}"),
            ActionType::DecreaseQty => {
                assert!(
                    !same_receipt.any(|other| other.action_type == ActionType::ExcessWithinHorizon)
                );
                assert!(
                    matches!((message.suggested_qty, message.scheduled_qty),
                    (Some(new), Some(old)) if Decimal::ZERO < new && new < old),
                    "{message:?}"
                );
            }
            _ => {}
        }
    }
    Ok(result)
}
