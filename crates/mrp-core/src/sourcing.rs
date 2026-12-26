//! Source selection for one item and site on a calendar day.

use chrono::NaiveDate;

use crate::{ItemSource, PlanningSnapshot, SourceType};

impl ItemSource {
    /// Returns whether the source is active and valid on a day.
    #[must_use]
    pub fn valid_on(&self, day: NaiveDate) -> bool {
        self.active
            && self.effective_date.is_none_or(|start| start <= day)
            && self.expiration_date.is_none_or(|end| day <= end)
    }
}

/// Return the choice day and all sources valid then, preferring earlier days in a gap.
///
/// The day is limited to the snapshot interval. The sources follow their IDs.
/// The list is empty if no active source is valid within the interval.
pub fn sources_for<'a>(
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

/// Availability of the last split and the release status for dated needs.
#[derive(Debug)]
pub(crate) enum Timing {
    /// A reorder point lot has no need date.
    Reorder(NaiveDate),
    /// Every required release meets the fence and any refill arrives by its refill day.
    OnTime(NaiveDate),
    /// A required release precedes the fence or a refill arrives after its refill day.
    Late(NaiveDate),
}

/// Return the preferred source together with its precomputed lots.
///
/// For a phantom, timing returns None and only make sources qualify.
pub(crate) fn choose<'a, T>(
    candidates: impl IntoIterator<Item = (&'a ItemSource, T)>,
    timing: impl Fn(&T) -> Option<Timing>,
) -> Option<(&'a ItemSource, T)> {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Rank {
        PriorityFirst(u32, NaiveDate),
        Late(NaiveDate, u32),
        Phantom(u32),
    }

    candidates
        .into_iter()
        .filter_map(|(source, lots)| {
            let rank = match timing(&lots) {
                Some(Timing::Reorder(date) | Timing::OnTime(date)) => {
                    Rank::PriorityFirst(source.priority, date)
                }
                Some(Timing::Late(date)) => Rank::Late(date, source.priority),
                None if source.source_type == SourceType::Make => Rank::Phantom(source.priority),
                None => return None,
            };
            Some((rank, source, lots))
        })
        .min_by_key(|(rank, source, _)| (*rank, &source.id))
        .map(|(_, source, lots)| (source, lots))
}
