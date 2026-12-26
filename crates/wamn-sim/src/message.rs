//! The text of a failed run for the planner.
//!
//! Errors of MRP and the scheduler contain keys of the database, and their
//! texts can contain a stack.

use std::collections::BTreeMap;

use mrp_core::ExtKey;
use sim_core::charts::SalesLineOwner;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::data_set;

/// Begin of the stack that an error can append to its text.
const STACK: &str = "\n   0: ";

/// Business number of each record that an error can name.
///
/// A source has no number, so its item, its site and its origin describe it. The item, the
/// site and the date describe a forecast.
const NUMBERS: &str = "
    SELECT id, number FROM item WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM location WHERE id = ANY($1)
    UNION ALL SELECT id, code FROM calendar WHERE id = ANY($1)
    UNION ALL SELECT id, code FROM shift_calendar WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM demand_pool WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM vendor WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM work_center WHERE id = ANY($1)
    UNION ALL SELECT id, code FROM sched_resource WHERE id = ANY($1)
    UNION ALL SELECT id, code FROM sched_resource_group WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM bom WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM bom_revision WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM bom_operation WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM bom_operation_line WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM purchase_order_line WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM purchase_order_line_release WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM sales_order_line WHERE id = ANY($1)
    UNION ALL SELECT id, number FROM sales_order_line_release WHERE id = ANY($1)
    UNION ALL
    SELECT f.id, i.number || ' at ' || l.number || ' on ' || to_char(f.bucket_date, 'YYYY-MM-DD')
    FROM demand_forecast f JOIN item i ON i.id = f.item_id
    JOIN location l ON l.id = f.site_location_id
    WHERE f.id = ANY($1)
    UNION ALL
    SELECT s.id, i.number || ' at ' || l.number || CASE s.source_type
               WHEN 'make' THEN ' (make with BOM ' || b.number || ')'
               WHEN 'buy' THEN ' (buy from ' || v.number || ')'
               ELSE ' (transfer from ' || o.number || ')' END
    FROM item_source s JOIN item i ON i.id = s.item_id
    JOIN location l ON l.id = s.site_location_id
    LEFT JOIN bom b ON b.id = s.bom_id
    LEFT JOIN vendor v ON v.id = s.vendor_id
    LEFT JOIN location o ON o.id = s.src_site_location_id
    WHERE s.id = ANY($1)";

/// Returns the text of a failure with business numbers and with its message on one line.
///
/// The stack follows from the second line on. A record that no longer exists
/// keeps its ID, and all of them keep it if the database does not answer.
pub(crate) async fn readable(db: &mut PgConnection, text: &str) -> String {
    let (message, stack) = text.split_at(text.find(STACK).unwrap_or(text.len()));
    let message = without_syntax(message);
    let ids = ids(&message);
    let numbers = if ids.is_empty() {
        Vec::new()
    } else {
        let rows = sqlx::query_as(NUMBERS).bind(&ids).fetch_all(&mut *db).await;
        let mut numbers: Vec<(Uuid, String)> = rows.unwrap_or_default();
        // The orders of a data set are in no live table.
        let rest = |id: &Uuid| numbers.iter().all(|(known, _)| known != id);
        let rest: Vec<_> = ids.into_iter().filter(rest).collect();
        if !rest.is_empty() {
            numbers.extend(data_set::numbers(db, &rest).await.unwrap_or_default());
        }
        numbers
    };
    one_line(&with_numbers(message, &numbers.into_iter().collect())) + stack
}

/// Replaces the IDs of sales lines by their numbers.
///
/// The database does not know a generated line, so [readable] cannot replace it.
pub(crate) fn with_lines(text: &str, owners: &BTreeMap<ExtKey, SalesLineOwner>) -> String {
    let mut numbers = BTreeMap::new();
    for id in ids(text) {
        let owner = owners.get(&ExtKey(id.to_string()));
        if let Some((_, line)) = owner.and_then(|owner| owner.numbers.as_ref()) {
            numbers.insert(id, line.clone());
        }
    }
    with_numbers(text.to_owned(), &numbers)
}

/// Returns every ID in the text.
fn ids(text: &str) -> Vec<Uuid> {
    text.split(|c: char| !c.is_ascii_hexdigit() && c != '-')
        .filter_map(|word| Uuid::try_parse(word).ok())
        .collect()
}

fn with_numbers(mut text: String, numbers: &BTreeMap<Uuid, String>) -> String {
    for (id, number) in numbers {
        text = text.replace(&id.to_string(), number);
    }
    text
}

/// Replaces the program syntax of an item at a site and of a key by plain words.
fn without_syntax(text: &str) -> String {
    let text = unwrap(text, "NodeKey { item_id: ", " }", |node| {
        let (item, site) = node.split_once(", site_location_id: ")?;
        Some(format!("item {item} at site {site}"))
    });
    unwrap(&text, "ExtKey(\"", "\")", |key| Some(key.to_owned()))
}

/// Replaces each text between `start` and `end`, together with both, if `plain` knows it.
fn unwrap(text: &str, start: &str, end: &str, plain: impl Fn(&str) -> Option<String>) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(start) {
        result += before;
        if let Some((inner, after)) = after.split_once(end)
            && let Some(inner) = plain(inner)
        {
            result += &inner;
            rest = after;
        } else {
            result += start;
            rest = after;
        }
    }
    result + rest
}

fn one_line(text: &str) -> String {
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    lines.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use mrp_core::{ExtKey, NodeKey};
    use sim_core::charts::SalesLineOwner;
    use uuid::Uuid;

    use super::{ids, one_line, with_lines, with_numbers, without_syntax};

    #[test]
    fn keys_of_a_debug_text_become_numbers() {
        let [item, site, source] = [1, 2, 3].map(Uuid::from_u128);
        let node = NodeKey {
            item_id: ExtKey(item.to_string()),
            site_location_id: ExtKey(site.to_string()),
        };
        let sources = [ExtKey(source.to_string())];
        let text = without_syntax(&format!("no route for {node:?} with {sources:?}, {node:?}"));
        assert_eq!(ids(&text), [item, site, source, item, site]);
        let numbers = [(item, "PUMP".to_owned()), (site, "WEST".to_owned())];
        assert_eq!(
            with_numbers(text, &numbers.into()),
            format!("no route for item PUMP at site WEST with [{source}], item PUMP at site WEST")
        );
    }

    #[test]
    fn a_generated_line_has_its_number() {
        let [line, live, other] = [1, 2, 3].map(Uuid::from_u128);
        let owner = |numbers: Option<(&str, &str)>| SalesLineOwner {
            sales_order_id: ExtKey("order".into()),
            customer_id: ExtKey("customer".into()),
            numbers: numbers.map(|(order, line)| (order.into(), line.into())),
        };
        let key = |id: Uuid| ExtKey(id.to_string());
        let owners = [
            (key(line), owner(Some(("SIM-W-3", "SIM-W-3-1")))),
            (key(live), owner(None)),
        ];
        let text = format!("late: {line}, {live}, {other}");
        assert_eq!(
            with_lines(&text, &owners.into()),
            format!("late: SIM-W-3-1, {live}, {other}")
        );
    }

    #[test]
    fn other_texts_keep_their_words() {
        for text in [
            "",
            "NodeKey { item_id: x",
            "ExtKey(\"a",
            "NodeKey { item_id: x }",
            "a-b 12",
        ] {
            assert_eq!(without_syntax(text), text);
            assert!(ids(text).is_empty());
        }
        assert_eq!(
            one_line("operation a\nb:\r\n  no rate\n"),
            "operation a b: no rate"
        );
    }
}
