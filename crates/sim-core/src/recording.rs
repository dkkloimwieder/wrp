//! Independent, deterministic limits for optional simulation recordings.
use crate::item_check::CheckSums;
use chrono::NaiveDate;

/// Remaining values and bytes of one recording in one case.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    values: usize,
    bytes: usize,
}
impl Budget {
    /// Divides both limits before any worker starts. Shared data uses one slot.
    #[must_use]
    pub fn new(values: usize, bytes: usize, slots: usize) -> Self {
        let slots = slots.max(1);
        Self {
            values: values / slots,
            bytes: bytes / slots,
        }
    }
    /// Reserves a batch or returns None. Discard the entire recording on failure.
    pub fn reserve(&mut self, values: usize, bytes: usize) -> Option<()> {
        let values = self.values.checked_sub(values)?;
        let bytes = self.bytes.checked_sub(bytes)?;
        *self = Self { values, bytes };
        Some(())
    }
}

/// Each case starts with the same independent allowances.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Allowances {
    shared_stops: Budget,
}

impl Allowances {
    pub(crate) fn new(slots: usize) -> Self {
        Self {
            shared_stops: Budget::new(1_000_000, 128 << 20, slots),
        }
    }
}

/// Optional rows of a finished case. None means that the recording was omitted.
#[derive(Debug, Default)]
pub struct Recordings {
    /// Open stop seconds after removing shared stops counted by an earlier center.
    /// Only weeks that differ from the ordinary center week need a row.
    pub shared_stops: Option<Vec<(usize, NaiveDate, Vec<i64>)>>,
}
impl Recordings {
    pub(crate) fn record(&mut self, checks: &CheckSums, allowances: Allowances) {
        self.shared_stops = shared_stops(checks, allowances.shared_stops);
    }
}

fn shared_stops(
    checks: &CheckSums,
    mut budget: Budget,
) -> Option<Vec<(usize, NaiveDate, Vec<i64>)>> {
    let mut rows = Vec::new();
    for (center, week, seconds) in checks.shared_stops() {
        let count = seconds.size_hint().1?;
        budget.reserve(count, 192usize.checked_add(count.checked_mul(8)?)?)?;
        rows.push((
            center,
            week,
            seconds.map(i64::try_from).collect::<Result<_, _>>().ok()?,
        ));
    }
    Some(rows)
}
