//! Text tables of a stored run.

use std::fmt::Write as _;

use rust_decimal::{Decimal, RoundingStrategy};
use sim_core::report::{CaseStatistics, Outcomes, Statistic, report};
use sim_core::result::{TRIAL_VALUES, ValueType};

use crate::StoredRun;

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
        "Simulation run {}  status {status}  trials {} of {}  replans {} of {}\n",
        record.id,
        record.trials_done,
        record.trials_total,
        record.replans_done,
        record.replans_total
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
    // The store has only completed cases, one for each policy.
    let reports = report(results).into_iter();
    let reports: Vec<_> = reports
        .filter_map(|case| Some((case.policy, case.outcome.ok()?)))
        .collect();
    let trials = results.first().map_or(0, |case| case.trials().len());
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
            let cells = [
                compared.missed_lines,
                compared.stock_value,
                compared.setup_hours,
            ]
            .map(outcomes);
            Some((policy.clone(), cells.to_vec()))
        })
        .collect();
    if !compared.is_empty() {
        let title = format!("Trials better / equal / worse than policy {}", reports[0].0);
        write_table(
            &mut text,
            &title,
            &["missed lines", "stock value", "setup hours"],
            &compared,
        );
    }
    text
}

// A mean of whole numbers can have decimal places.
fn whole_number(value: Decimal) -> String {
    let value = value.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    value.normalize().to_string()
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
