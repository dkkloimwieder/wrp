//! Text tables of a stored run.

use std::fmt::Write as _;

use rust_decimal::{Decimal, RoundingStrategy};
use sim_core::item_settings::ItemChange;
use sim_core::registry::{self, Place};
use sim_core::report::{CaseStatistics, Outcomes, Statistic, report};
use sim_core::result::{TRIAL_VALUES, ValueType};

use crate::{CheckAnswer, StoredRun};

/// A group of values that fits next to the policy names.
type Group = (&'static str, &'static [(&'static str, &'static str)]);

// Each group is one part of the table, with one line for each policy.
const GROUPS: &[Group] = &[
    (
        "Sales lines",
        &[
            ("lines_due", "due"),
            ("lines_on_time", "on time"),
            ("missed_lines", "missed"),
            ("lines_late", "shipped late"),
            ("lines_not_shipped", "not shipped"),
        ],
    ),
    (
        "Days past the need date",
        &[
            ("average_days_late", "average late"),
            ("max_days_late", "highest late"),
            ("average_age_not_shipped", "average not shipped"),
            ("average_days_late_all", "average of both"),
        ],
    ),
    (
        "Average value at estimated cost",
        &[
            ("stock_value_avg", "stock"),
            ("purchased_value_avg", "purchased"),
            ("assembly_value_avg", "assemblies"),
            ("finished_value_avg", "finished"),
            ("wip_value_avg", "in work"),
            ("transit_value_avg", "in transit"),
            ("processing_value_avg", "in processing"),
        ],
    ),
    (
        "Highest value at estimated cost",
        &[
            ("stock_value_max", "stock"),
            ("purchased_value_max", "purchased"),
            ("assembly_value_max", "assemblies"),
            ("finished_value_max", "finished"),
            ("wip_value_max", "in work"),
            ("transit_value_max", "in transit"),
            ("processing_value_max", "in processing"),
        ],
    ),
    (
        "Hours",
        &[
            ("setup_hours", "setup"),
            ("run_hours", "run"),
            ("stop_hours", "stop"),
            ("stop_open_hours", "stop in open hours"),
        ],
    ),
    (
        "Cost of completed jobs",
        &[
            ("output_standard_cost", "output at standard"),
            ("job_cost_at_standard", "job cost"),
            ("cause_lot_size", "lot size"),
            ("cause_run_time", "run time"),
            ("cause_material", "material"),
            ("cause_scrap", "scrap"),
            ("cause_source", "source"),
        ],
    ),
    (
        "Cost outside the completed jobs",
        &[
            ("cause_source_received", "source of received units"),
            ("loss_value", "losses"),
        ],
    ),
    (
        "Lost units",
        &[
            ("scrapped_value", "scrapped"),
            ("reduced_orders", "reduced orders"),
        ],
    ),
];

/// Formats a run as text with one line for each policy in each group of values.
///
/// With several trials a cell has the mean and the values at 10, 50 and 90
/// percent. With one trial it has only the value. A run without results
/// gives only its state and the warnings of its start data. The hours of each work center are not in the text.
#[must_use]
pub fn format_run(run: &StoredRun) -> String {
    let record = &run.record;
    let status = record.status.name();
    let mut text = format!(
        "Simulation run {}  status {status}  trials {} of {}  schedules {} of {}\n",
        record.id,
        record.trials_done,
        record.trials_total,
        record.replans_done,
        record.replans_total
    );
    let [orders, stock, preset] = record.start_choices().map(|(_, value)| value);
    let preset = preset.as_str().map(|name| format!(", preset {name}"));
    let _ = writeln!(
        text,
        "Orders: {}{}\nStock: {}",
        orders.as_str().unwrap_or_default(),
        preset.unwrap_or_default(),
        stock.as_str().unwrap_or_default()
    );
    if let Some(message) = &record.error_message {
        text.push_str(message);
        text.push('\n');
    }
    for warning in record.warnings.iter().flatten() {
        let _ = writeln!(text, "Warning: {warning}");
    }
    let Some(results) = &run.results else {
        return text;
    };
    let several = results.iter().any(|row| row.case.condition > 0);
    let label = |policy: &str, condition: &str| {
        if several {
            format!("{policy} / {condition}")
        } else {
            policy.to_owned()
        }
    };
    let changes = results.iter();
    let changes = changes.map(|case| (label(&case.policy, &case.condition), &*case.item_changes));
    write_changes(&mut text, changes);
    let reports = report(results).into_iter();
    let mut completed = Vec::new();
    for case in reports {
        let name = label(&case.policy, &case.condition);
        match case.outcome {
            Ok(statistics) => completed.push((name, statistics)),
            Err(message) => {
                let message = message.lines().next().unwrap_or_default();
                let _ = writeln!(text, "Failed: {name}: {message}");
            }
        }
    }
    let reports = completed;
    let trials = results.iter().map(|case| case.trials().len()).max();
    let trials = trials.unwrap_or(0);
    if trials > 1 {
        let _ = writeln!(
            text,
            "Values: mean (10 % / 50 % / 90 %) of {trials} trials. A trial without a value does not count."
        );
    }
    for (title, columns) in GROUPS {
        let rows = reports.iter().map(|(policy, statistics)| {
            let cells = columns.iter().map(|(name, _)| cell(statistics, name));
            (policy.clone(), cells.collect())
        });
        write_table(
            &mut text,
            title,
            &columns
                .iter()
                .map(|(_, heading)| *heading)
                .collect::<Vec<_>>(),
            &rows.collect::<Vec<_>>(),
        );
    }
    let extra_days: Vec<_> = reports
        .iter()
        .filter_map(|(policy, statistics)| {
            let days = statistics.extra_days?;
            let cells = [
                whole_number(days.mean),
                days.max.to_string(),
                whole_number(days.open_lines_mean),
                days.open_lines_max.to_string(),
            ];
            Some((policy.clone(), cells.to_vec()))
        })
        .collect();
    if !extra_days.is_empty() {
        write_table(
            &mut text,
            "Extra days after the counted days",
            &["mean", "highest", "mean open lines", "highest open lines"],
            &extra_days,
        );
    }
    let compared: Vec<_> = reports
        .iter()
        .filter_map(|(policy, statistics)| {
            let compared = statistics.compared_with_first?;
            let values = [
                compared.missed_lines,
                compared.lines_on_time,
                compared.lines_not_shipped,
                compared.average_days_late_all,
                compared.stock_value,
                compared.setup_hours,
            ];
            Some((policy, values))
        })
        .collect();
    if !compared.is_empty() {
        let place = if several {
            " in the same condition"
        } else {
            ""
        };
        let headings = [
            "missed lines",
            "lines on time",
            "not shipped",
            "average days late",
            "stock value",
            "setup hours",
        ];
        let first = &results[0].policy;
        let mut write = |title: &str, cell: fn(Outcomes) -> String| {
            let rows = compared.iter();
            let rows = rows.map(|(policy, values)| ((*policy).clone(), values.map(cell).to_vec()));
            let title = format!("{title} policy {first}{place}");
            write_table(&mut text, &title, &headings, &rows.collect::<Vec<_>>());
        };
        write("Trials better / equal / worse than", outcomes);
        write("Mean difference (10 % / 90 %) from", difference);
    }
    text
}

// A mean of whole numbers can have decimal places.
fn whole_number(value: Decimal) -> String {
    let value = value.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    value.normalize().to_string()
}

/// Formats the answer of a check as text.
#[must_use]
pub fn format_check(answer: &CheckAnswer) -> String {
    let mut text = String::from(if answer.can_start {
        "The simulation can start.\n"
    } else {
        "The simulation cannot start.\n"
    });
    for error in &answer.errors {
        // A fault of a setting names its field. Its text goes on after it.
        let field = error["field"].as_str().map(|field| format!("{field} "));
        let message = error["message"].as_str().unwrap_or_default();
        let _ = writeln!(text, "Error: {}{message}", field.unwrap_or_default());
    }
    for warning in &answer.warnings {
        let _ = writeln!(text, "Warning: {warning}");
    }
    let number = |value: Option<u32>| value.map_or_else(|| "-".to_owned(), |n| n.to_string());
    let _ = writeln!(
        text,
        "Days: {} warm-up and {} counted. Longest chain of lead times: {} days.",
        number(answer.warm_up_days),
        number(answer.days),
        number(answer.longest_chain_days)
    );
    if let Some(orders) = &answer.orders {
        let count = |value: Option<usize>| value.map_or_else(|| "-".to_owned(), |n| n.to_string());
        let load = orders.load.as_ref().and_then(|load| load.highest_pct);
        let load = load.map(|load| format!(" Highest load of a work center: {load:.1} percent."));
        let _ = writeln!(
            text,
            "Orders: {}. {} sales lines, {} of them due in the counted days.{}",
            orders.from.name(),
            count(orders.lines),
            count(orders.lines_due_in_counted_days),
            load.unwrap_or_default()
        );
    }
    if let Some(stock) = &answer.stock {
        let count = |value: Option<usize>| value.map_or_else(|| "-".to_owned(), |n| n.to_string());
        let value = stock
            .value
            .map_or_else(|| "-".to_owned(), |n| format!("{n:.2}"));
        let _ = writeln!(
            text,
            "Stock: {}. {} items with units, {} needed items without a unit. Value: {value}.",
            stock.from.name(),
            count(stock.items),
            count(stock.items_without_stock),
        );
    }
    for (title, entries) in [
        ("Policies", &answer.policies),
        ("Conditions", &answer.conditions),
    ] {
        if entries.is_empty() {
            continue;
        }
        let _ = writeln!(text, "{title}");
        for entry in entries {
            let name = entry["name"].as_str().unwrap_or_default();
            let _ = writeln!(text, "  {} {name}", entry["number"]);
        }
    }
    if answer.left_out > 0 {
        let _ = writeln!(text, "Left out as equal: {}", answer.left_out);
    }
    let name = |list: &[serde_json::Value], number: u32| {
        let index = usize::try_from(number).unwrap_or_default().checked_sub(1);
        let entry = index.and_then(|index| list.get(index));
        let name = entry.and_then(|entry| entry["name"].as_str());
        name.unwrap_or_default().to_owned()
    };
    let label = |policy: u32, condition: u32| {
        let policy = name(&answer.policies, policy);
        match answer.conditions.len() {
            0 | 1 => policy,
            _ => format!("{policy} / {}", name(&answer.conditions, condition)),
        }
    };
    let cases = answer.cases.iter().flatten();
    for case in cases.clone() {
        if let Some(message) = &case.error_message {
            let case = label(case.policy_number, case.condition_number);
            let _ = writeln!(text, "Failed: {case}: {message}");
        }
    }
    write_changes(
        &mut text,
        cases.map(|case| {
            let label = label(case.policy_number, case.condition_number);
            (label, &*case.item_changes)
        }),
    );
    if let (Some(trials), Some(mrp_runs), Some(schedules)) =
        (answer.trials, answer.mrp_runs, answer.replans)
    {
        let _ = writeln!(
            text,
            "Trials: {trials}. MRP runs: {mrp_runs}. Schedules: {schedules}."
        );
    }
    if let Some(estimate) = &answer.estimate {
        let (hours, rest) = (estimate.seconds / 3_600, estimate.seconds % 3_600);
        let _ = writeln!(
            text,
            "Expected time: {hours} h {} min {} s, without the read of the data. Extra days can add time. Run {} needed {} s for each MRP run with its schedule.",
            rest / 60,
            rest % 60,
            estimate.from_run,
            estimate.seconds_per_replan.round_dp(6).normalize()
        );
    }
    text
}

/// Writes what the item settings changed, if a policy has any.
fn write_changes<'a>(
    text: &mut String,
    cases: impl IntoIterator<Item = (String, &'a [ItemChange])>,
) {
    let average = |value: Option<Decimal>| {
        value.map_or_else(|| "-".to_owned(), |value| value.normalize().to_string())
    };
    let mut rows = Vec::new();
    for (label, changes) in cases {
        for change in changes {
            let setting = registry::setting(Place::ItemSettings, change.setting);
            let cells = vec![
                setting.map_or(change.setting, |row| row.label).to_owned(),
                change.group.plural().to_owned(),
                change.items.to_string(),
                change.changed.to_string(),
                change.not_possible.to_string(),
                average(change.average_before),
                average(change.average_after),
            ];
            rows.push((label.clone(), cells));
        }
    }
    if rows.is_empty() {
        return;
    }
    let headings = [
        "setting",
        "group",
        "items",
        "changed",
        "not possible",
        "average before",
        "average after",
    ];
    write_table(text, "Changed item settings", &headings, &rows);
    text.push('\n');
}

fn cell(statistics: &CaseStatistics, name: &str) -> String {
    // A mean of whole numbers can have decimal places.
    let whole = TRIAL_VALUES
        .iter()
        .any(|info| info.name == name && info.value_type == ValueType::Integer);
    let number = |value: Option<Decimal>| {
        let Some(value) = value else {
            return "-".to_owned();
        };
        let value = value.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
        if whole {
            value.normalize().to_string()
        } else {
            format!("{value:.2}")
        }
    };
    match statistics.values[name] {
        Statistic::Single { value } => number(value),
        Statistic::Several { mean: None, .. } => number(None),
        Statistic::Several {
            mean,
            p10,
            p50,
            p90,
            ..
        } => format!(
            "{} ({} / {} / {})",
            number(mean),
            number(p10),
            number(p50),
            number(p90)
        ),
    }
}

fn outcomes(counts: Outcomes) -> String {
    format!("{} / {} / {}", counts.better, counts.equal, counts.worse)
}

fn difference(size: Outcomes) -> String {
    let [mean, p10, p90] = [size.mean, size.p10, size.p90]
        .map(|value| value.map_or_else(|| "-".to_owned(), whole_number));
    format!("{mean} ({p10} / {p90})")
}

fn write_table(text: &mut String, title: &str, headings: &[&str], rows: &[(String, Vec<String>)]) {
    let width = |cells: &mut dyn Iterator<Item = &str>| {
        cells.map(|cell| cell.chars().count()).max().unwrap_or(0)
    };
    let first = width(&mut rows.iter().map(|(name, _)| name.as_str()).chain(["policy"]));
    let widths: Vec<usize> = headings
        .iter()
        .enumerate()
        .map(|(column, heading)| {
            width(
                &mut rows
                    .iter()
                    .map(|(_, cells)| cells[column].as_str())
                    .chain([*heading]),
            )
        })
        .collect();
    let _ = writeln!(text, "\n{title}");
    let mut line = |name: &str, cells: &mut dyn Iterator<Item = &str>| {
        let _ = write!(text, "{name:<first$}");
        for (cell, width) in cells.zip(&widths) {
            let _ = write!(text, "  {cell:>width$}");
        }
        text.push('\n');
    };
    line("policy", &mut headings.iter().copied());
    for (name, cells) in rows {
        line(name, &mut cells.iter().map(String::as_str));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use sim_core::result::TRIAL_VALUES;

    #[test]
    fn the_groups_show_each_value_once() {
        let shown: Vec<_> = super::GROUPS
            .iter()
            .flat_map(|(_, columns)| columns.iter().map(|(name, _)| *name))
            .collect();
        let values: Vec<_> = TRIAL_VALUES.iter().map(|info| info.name).collect();
        assert_eq!(shown.len(), values.len());
        assert_eq!(
            shown.into_iter().collect::<BTreeSet<_>>(),
            values.into_iter().collect()
        );
    }
}
