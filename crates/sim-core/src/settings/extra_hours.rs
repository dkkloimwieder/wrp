//! Extra hours of single work centers in a policy.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::Faults;

/// Most work centers with extra hours in a policy.
pub const MAX_EXTRA_HOURS: usize = 20;

/// Longer working days of one work center. The stored shifts never change.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraHours {
    /// Number of the work center.
    pub work_center: String,
    /// Number of the site.
    pub site: String,
    /// Hours that each station works longer after its last shift of a day.
    #[serde(with = "rust_decimal::serde::str")]
    pub hours: Decimal,
}

impl ExtraHours {
    /// Returns the extra seconds of a day. Valid settings have a whole number.
    pub(crate) fn seconds(&self) -> u32 {
        let seconds = self.hours.checked_mul(Decimal::from(3_600));
        seconds
            .and_then(|seconds| u32::try_from(seconds).ok())
            .unwrap_or(0)
    }
}

pub(super) fn validate(entries: &[ExtraHours], path: &str, faults: &mut Faults) {
    faults.check(
        entries.len() <= MAX_EXTRA_HOURS,
        path,
        format!("must have at most {MAX_EXTRA_HOURS} entries"),
    );
    let mut places = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let path = format!("{path}[{index}]");
        let place = format!("{path}.hours");
        let limits = Decimal::ZERO..=Decimal::from(24);
        faults.check(
            limits.contains(&entry.hours),
            &place,
            "must be from 0 to 24",
        );
        faults.check(
            entry.hours.normalize().scale() <= 2,
            &place,
            "must have at most 2 decimal places",
        );
        let first = *places
            .entry((&entry.work_center, &entry.site))
            .or_insert(index);
        faults.check(
            first == index,
            path,
            format!(
                "is equal to the work center and the site of entry {}",
                first + 1
            ),
        );
    }
}
