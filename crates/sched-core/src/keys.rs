//! Business keys of planned orders, equal for every run with the same plan.
//!
//! The scheduler sorts by these keys, so two callers must write them in the
//! same way. A key contains no identifier of a database.

use std::collections::BTreeMap;

use rust_decimal::Decimal;

/// Joins durable key parts, escaping literal backslashes and separators.
pub fn joined_key(parts: &[&str]) -> String {
    let mut key = String::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            key.push('/');
        }
        for ch in part.chars() {
            if matches!(ch, '\\' | '/') {
                key.push('\\');
            }
            key.push(ch);
        }
    }
    key
}

/// Business values that identify a planned order or a planned transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedKey<'a> {
    /// Whether the order is firm.
    pub firm: bool,
    /// Item number.
    pub item: &'a str,
    /// Site number of the origin, only for a transfer.
    pub origin: Option<&'a str>,
    /// Site number of the production, or of the destination of a transfer.
    pub site: &'a str,
    /// Number of the demand pool.
    pub pool: &'a str,
    /// Release date in the form 2026-01-31.
    pub release_date: &'a str,
    /// Receipt date in the form 2026-01-31.
    pub receipt_date: &'a str,
    /// Good units in the text of [quantity_text].
    pub quantity: &'a str,
}

/// Returns the durable key of a planned order or a planned transfer.
///
/// Equal orders have equal keys. Number them with [number_duplicates].
pub fn planned_key(order: &PlannedKey<'_>) -> String {
    let source = match (order.firm, order.origin.is_some()) {
        (false, false) => "planned",
        (true, false) => "firm_planned_order",
        (false, true) => "planned_transfer",
        (true, true) => "firm_planned_transfer",
    };
    let mut parts = vec![order.item];
    parts.extend(order.origin);
    parts.extend([
        order.site,
        order.pool,
        order.release_date,
        order.receipt_date,
        order.quantity,
    ]);
    format!("{source}:{}", joined_key(&parts))
}

/// Writes a quantity without trailing zeros after the decimal point.
pub fn quantity_text(quantity: Decimal) -> String {
    quantity.normalize().to_string()
}

/// Makes equal keys unique with a number, such as `#2` for the second one.
///
/// The rank decides which of the equal keys comes first. That one keeps its key.
/// The result has the order of the input. Give each key its own rank, or equal
/// keys with equal ranks follow the order of the input. For planned orders, rank
/// by split index and then by the sequence of the plan.
pub fn number_duplicates<R: Ord>(keys: impl IntoIterator<Item = (R, String)>) -> Vec<String> {
    let (ranks, mut keys): (Vec<R>, Vec<String>) = keys.into_iter().unzip();
    let mut by_rank: Vec<_> = ranks.iter().zip(&mut keys).collect();
    by_rank.sort_by_key(|(rank, _)| *rank);
    let mut counts = BTreeMap::new();
    for (_, key) in by_rank {
        let count = counts.entry(key.clone()).or_insert(0_u64);
        *count += 1;
        if *count > 1 {
            key.push_str(&format!("#{count}"));
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use super::{PlannedKey, joined_key, number_duplicates, planned_key, quantity_text};

    #[test]
    fn separators_in_a_part_do_not_split_it() {
        assert_eq!(joined_key(&["a", "b"]), "a/b");
        assert_eq!(joined_key(&["a/b", "c\\"]), "a\\/b/c\\\\");
        assert_ne!(joined_key(&["a/b", "c"]), joined_key(&["a", "b/c"]));
    }

    #[test]
    fn planned_keys_name_the_type_and_the_origin() {
        let quantity = quantity_text(Decimal::new(2_500_000, 6));
        let mut order = PlannedKey {
            firm: false,
            item: "bolt",
            origin: None,
            site: "east",
            pool: "COMMON",
            release_date: "2026-01-05",
            receipt_date: "2026-01-06",
            quantity: &quantity,
        };
        let values = "east/COMMON/2026-01-05/2026-01-06/2.5";
        assert_eq!(planned_key(&order), format!("planned:bolt/{values}"));
        order.firm = true;
        assert_eq!(
            planned_key(&order),
            format!("firm_planned_order:bolt/{values}")
        );
        order.origin = Some("west");
        assert_eq!(
            planned_key(&order),
            format!("firm_planned_transfer:bolt/west/{values}")
        );
        order.firm = false;
        assert_eq!(
            planned_key(&order),
            format!("planned_transfer:bolt/west/{values}")
        );
    }

    #[test]
    fn whole_quantities_keep_their_zeros() {
        for (mantissa, scale, text) in [(100, 0, "100"), (1_000_000, 6, "1"), (0, 6, "0")] {
            assert_eq!(quantity_text(Decimal::new(mantissa, scale)), text);
        }
    }

    #[test]
    fn duplicates_count_by_rank_and_stay_in_place() {
        let keys = [(3, "a"), (1, "b"), (2, "a"), (1, "a"), (9, "c")];
        assert_eq!(
            number_duplicates(keys.map(|(rank, key)| (rank, key.to_owned()))),
            ["a#3", "b", "a#2", "a", "c"]
        );
    }
}
