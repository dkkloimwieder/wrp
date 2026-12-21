//! Source selection for one item and site on a calendar day.

use chrono::NaiveDate;

use crate::{ItemSource, NodeKey, PlanError, PlanningSnapshot, error};

/// Select the sole active source on the closest day within the validated horizon.
pub(crate) fn source_on<'a>(
    sources: &[&'a ItemSource],
    node: &NodeKey,
    day: NaiveDate,
    snapshot: &PlanningSnapshot,
) -> Result<&'a ItemSource, PlanError> {
    let day = day.clamp(snapshot.snapshot_date, snapshot.calc_horizon_date);
    let active = sources.iter().copied().filter(|s| s.active);
    let mut valid = active.clone().filter(|s| {
        s.effective_date.is_none_or(|start| start <= day)
            && s.expiration_date.is_none_or(|end| day <= end)
    });
    let Some(first) = valid.next() else {
        let before = active
            .clone()
            .filter(|s| s.expiration_date.is_some_and(|end| end < day))
            .max_by_key(|s| (s.expiration_date, &s.id));
        let after = active
            .filter(|s| s.effective_date.is_some_and(|start| start > day))
            .min_by_key(|s| (s.effective_date, &s.id));
        let ids = before
            .into_iter()
            .chain(after)
            .map(|s| s.id.clone())
            .collect();
        return Err(error::missing_route(node.clone(), day, ids));
    };
    if let Some(second) = valid.next() {
        let mut ids: Vec<_> = [first, second]
            .into_iter()
            .chain(valid)
            .map(|s| s.id.clone())
            .collect();
        ids.sort_unstable();
        return Err(error::ambiguous_route(node.clone(), day, ids.into()));
    }
    Ok(first)
}
