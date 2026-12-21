//! Source selection for one item and site on a calendar day.

use chrono::NaiveDate;

use crate::{ItemSource, NodeKey, PlanError, PlanningSnapshot, SourceType, error};

impl ItemSource {
    pub(crate) fn valid_on(&self, day: NaiveDate) -> bool {
        self.active
            && self.effective_date.is_none_or(|start| start <= day)
            && self.expiration_date.is_none_or(|end| day <= end)
    }
}

/// Return the choice day and all sources valid then, preferring earlier days in a gap.
pub(crate) fn sources_for<'a>(
    sources: &[&'a ItemSource],
    day: NaiveDate,
    snapshot: &PlanningSnapshot,
) -> (NaiveDate, Vec<&'a ItemSource>) {
    let day = day.clamp(snapshot.snapshot_date, snapshot.calc_horizon_date);
    let choice_day = if sources.iter().any(|s| s.valid_on(day)) {
        day
    } else {
        let active = sources.iter().filter(|s| s.active);
        active
            .clone()
            .filter_map(|s| s.expiration_date)
            .filter(|&end| snapshot.snapshot_date <= end && end < day)
            .max()
            .or_else(|| {
                active
                    .filter_map(|s| s.effective_date)
                    .filter(|&start| day < start && start <= snapshot.calc_horizon_date)
                    .min()
            })
            .unwrap_or(day)
    };
    let mut valid: Vec<_> = sources
        .iter()
        .copied()
        .filter(|s| s.valid_on(choice_day))
        .collect();
    valid.sort_unstable_by_key(|s| &s.id);
    (choice_day, valid)
}

/// Return the preferred source together with its precomputed lots.
///
/// For an order, timing gives whether every lot can release on time and
/// the available date. For a phantom it returns None and only make sources qualify.
#[expect(dead_code, reason = "Netting still requires a single source until Q2")]
pub(crate) fn choose<'a, T>(
    candidates: impl IntoIterator<Item = (&'a ItemSource, T)>,
    timing: impl Fn(&T) -> Option<(bool, NaiveDate)>,
) -> Option<(&'a ItemSource, T)> {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Rank {
        OnTime(u32, NaiveDate),
        Late(NaiveDate, u32),
        Phantom(u32),
    }

    candidates
        .into_iter()
        .filter_map(|(source, lots)| {
            let rank = match timing(&lots) {
                Some((true, date)) => Rank::OnTime(source.priority, date),
                Some((false, date)) => Rank::Late(date, source.priority),
                None if source.source_type == SourceType::Make => Rank::Phantom(source.priority),
                None => return None,
            };
            Some((rank, source, lots))
        })
        .min_by_key(|(rank, source, _)| (*rank, &source.id))
        .map(|(_, source, lots)| (source, lots))
}

/// Require a single source until each planning caller supports alternatives.
pub(crate) fn source_on<'a>(
    sources: &[&'a ItemSource],
    node: &NodeKey,
    day: NaiveDate,
    snapshot: &PlanningSnapshot,
) -> Result<&'a ItemSource, PlanError> {
    let (day, valid) = sources_for(sources, day, snapshot);
    match valid.as_slice() {
        [source] => Ok(source),
        [] => Err(error::missing_route(node.clone(), day, Box::new([]))),
        _ => {
            let ids = valid.iter().map(|s| s.id.clone()).collect();
            Err(error::ambiguous_route(node.clone(), day, ids))
        }
    }
}
