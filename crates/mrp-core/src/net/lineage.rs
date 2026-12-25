//! Business keys for sorting needs within a pool and inputs across pools.

use std::cmp::Ordering;
use std::num::NonZeroU64;

use crate::{BomComponentLine, DemandRef, ExtKey, PlannedOrderId};

// The one-based order ID leaves zero available for the text variant.
// A missing line is a transfer dispatch.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Lineage<'a> {
    Planned(NonZeroU64, Option<&'a BomComponentLine>),
    #[expect(
        clippy::box_collection,
        reason = "keep the uncommon string header out of each 16-byte key"
    )]
    Text(Box<String>),
}

pub(super) fn order_key(id: PlannedOrderId) -> String {
    format!("order:planned:{:020}", id.0)
}

pub(super) fn component_key(parent: &str, line: &BomComponentLine) -> String {
    if line.durable_key.is_empty() {
        parent.to_owned()
    } else {
        format!("{parent}\0component:{}", line.durable_key)
    }
}

/// Joins the BOM lines from an order to one of its parts, as [Lineage::below_order] does.
pub(super) fn part_path(lines: &[String]) -> String {
    lines
        .iter()
        .map(|line| format!("\0component:{line}"))
        .collect()
}

impl<'a> Lineage<'a> {
    #[expect(clippy::expect_used, reason = "netting assigns order IDs from one")]
    pub(super) fn planned(id: PlannedOrderId, line: Option<&'a BomComponentLine>) -> Self {
        Self::Planned(
            NonZeroU64::new(id.0).expect("planned IDs start at one"),
            line,
        )
    }

    pub(super) fn text(key: String) -> Self {
        Self::Text(Box::new(key))
    }

    #[expect(
        clippy::unreachable,
        reason = "only generated needs omit their demand reference"
    )]
    pub(super) fn planned_demand(&self) -> (PlannedOrderId, DemandRef, Option<&ExtKey>) {
        let Self::Planned(id, line) = self else {
            unreachable!("only planned inputs omit demand details")
        };
        let id = PlannedOrderId(id.get());
        match line {
            Some(line) => (
                id,
                DemandRef::PlannedWorkOrder(id),
                Some(&line.bom_operation_line_id),
            ),
            None => (id, DemandRef::PlannedTransferOrder(id), None),
        }
    }

    pub(super) fn path(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Text(key) => key.as_str().into(),
            Self::Planned(id, line) => {
                let prefix = order_key(PlannedOrderId(id.get()));
                match line {
                    Some(line) => component_key(&prefix, line).into(),
                    None => prefix.into(),
                }
            }
        }
    }

    /// Returns the BOM lines from the planned order to its part, without the order.
    pub(super) fn below_order(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Text(key) => key.find('\0').map_or("", |at| &key[at..]).into(),
            Self::Planned(_, None) => "".into(),
            Self::Planned(_, Some(line)) => {
                let key = if line.durable_key.is_empty() {
                    &line.bom_operation_line_id.0
                } else {
                    &line.durable_key
                };
                format!("\0component:{key}").into()
            }
        }
    }

    pub(crate) fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            // Fixed-width IDs sort numerically. Nonempty suffixes all
            // start with the same separator and sort after the bare ID.
            (Self::Planned(a, x), Self::Planned(b, y)) => a.cmp(b).then_with(|| {
                x.map_or("", |l| l.durable_key.as_str())
                    .cmp(y.map_or("", |l| l.durable_key.as_str()))
            }),
            _ => self.path().cmp(&other.path()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Lineage, PlannedOrderId};
    use crate::fixture::SnapshotBuilder;

    #[test]
    fn comparison_matches_formatted_paths() {
        let mut b = SnapshotBuilder::default();
        let parent = b.item("parent");
        let child = b.item("child");
        let bom = b.bom(&parent);
        for _ in 0..6 {
            b.component(&bom, &child, 1);
        }
        let mut snapshot = b.build();
        let lines = &mut snapshot.boms[0].components;
        for (line, key) in lines.iter_mut().zip(["", "a", "a", "a\0", "é", "零"]) {
            line.durable_key = key.into();
        }
        let mut cases = Vec::new();
        for power in 1..=19 {
            let n = 10u64.pow(power);
            for id in [n - 1, n] {
                let prefix = format!("order:planned:{id:020}");
                for line in lines.iter().map(Some).chain([None]) {
                    let mut expected = prefix.clone();
                    if let Some(line) = line.filter(|l| !l.durable_key.is_empty()) {
                        expected.push_str(&format!("\0component:{}", line.durable_key));
                    }
                    cases.push((Lineage::planned(PlannedOrderId(id), line), expected.clone()));
                    cases.push((Lineage::text(expected.clone()), expected.clone()));
                    let nested = format!("{expected}\0component:é\0component:x");
                    cases.push((Lineage::text(nested.clone()), nested));
                }
            }
        }
        for (a, left) in &cases {
            for (b, right) in &cases {
                assert_eq!(a.compare(b), left.cmp(right));
            }
        }
    }
}
