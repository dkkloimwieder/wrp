//! Result rows of a simulation and the reads of stored runs.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sim_core::charts::Charts;
use sim_core::input::Case;
use sim_core::report::open_line_warnings;
use sim_core::result::{
    CaseTrials, ItemCost, SimulationResult, TrialValues, WorkCenterHours, round_stored, validate,
    validate_cases,
};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::{Error, cases, charts, error, settings};

// These limit the size of one JSON parameter. A trial has an entry for each
// work center. A run can have more than 100,000 item costs.
const TRIALS_PER_INSERT: usize = 100;
const ITEMS_PER_INSERT: usize = 5_000;

pub(crate) const READ_ONLY: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY";

const RUN_COLUMNS: &str = "id, engine_version, settings::text AS settings, status, trials_total,
    trials_done, replans_total, replans_done, started_at, heartbeat_at, completed_at, error_message,
    cancel_requested_at, warnings::text AS warnings, calculation_started_at, seconds_per_replan,
    open_replans,
    start_data::text AS start_data,
    (SELECT count(*)::integer FROM sim_case
     WHERE sim_run.status = 'completed' AND sim_run_id = sim_run.id AND sim_case.status = 'failed') AS failed_cases";

/// The state of a stored run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum RunStatus {
    /// The calculation runs, or its service stopped and no other run started since.
    Running,
    /// All results are stored.
    Completed,
    /// The run ended without results.
    Failed,
    /// Somebody canceled the run. It has no results.
    Canceled,
}

impl RunStatus {
    /// Returns the word of the database and the API for the state.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }
}

/// One row of `sim_run`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    /// The ID of the run.
    pub id: Uuid,
    /// The version of the program that ran the simulation.
    pub engine_version: String,
    /// The complete settings from the start of the run.
    pub settings: Value,
    /// The state of the run.
    pub status: RunStatus,
    /// Number of pairs of policy and trial.
    pub trials_total: u32,
    /// Number of finished pairs.
    pub trials_done: u32,
    /// Number of schedules of all pairs, with and without an MRP run, if each trial uses all extra days.
    pub replans_total: u32,
    /// Number of finished schedules, and of those that a finished trial did not need.
    ///
    /// It never falls. It reaches the total at the end of the last trial.
    pub replans_done: u32,
    /// The start of the run.
    pub started_at: DateTime<Utc>,
    /// The last sign of life, about every two seconds while the run is alive.
    pub heartbeat_at: DateTime<Utc>,
    /// The first request to cancel the run.
    ///
    /// A running run with this time still stops. It can only end as canceled.
    pub cancel_requested_at: Option<DateTime<Utc>>,
    /// The end of the run, absent while it runs.
    pub completed_at: Option<DateTime<Utc>>,
    /// The reason of a failed run.
    pub error_message: Option<String>,
    /// Facts about the start data that did not prevent the run.
    ///
    /// Absent until the run has read its start data without a problem. The end of a
    /// completed run adds a text for each policy with open lines after the extra days, and for
    /// each policy whose extra days an error ended.
    pub warnings: Option<Vec<String>>,
    /// The end of the read of the start data. Absent before it, and for an old run.
    pub calculation_started_at: Option<DateTime<Utc>>,
    /// Wall time of the calculation divided by the units that it really made.
    ///
    /// An MRP run with its schedule is one unit, and a schedule alone is 0.4 units.
    /// A run in progress has its speed until now. A failed or canceled run has none.
    pub seconds_per_replan: Option<Decimal>,
    /// Units that the open trials of a run in progress probably still make.
    pub open_replans: Option<u32>,
    /// Checksums of the start data by part. Absent for an old run.
    pub start_data: Option<Value>,
    /// Number of failed cases of a completed run.
    pub failed_cases: u32,
}

/// A stored run with the values of each policy and trial.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredRun {
    /// The row of the run.
    pub record: RunRecord,
    /// The values of every case in the order of [Case], absent until the run is completed.
    pub results: Option<Vec<CaseTrials>>,
}

impl RunRecord {
    /// Returns the note of the settings.
    #[must_use]
    pub fn note(&self) -> Option<&str> {
        self.settings.get("note")?.as_str()
    }

    /// Returns the settings without the fields that the start added.
    ///
    /// [parse_settings](crate::parse_settings) accepts them for a new run.
    #[must_use]
    pub fn start_settings(&self) -> Value {
        settings::without_added(&self.settings)
    }

    /// Returns the seed of the settings.
    #[must_use]
    pub fn seed(&self) -> Option<u64> {
        self.settings.get("seed")?.as_u64()
    }

    /// Returns the policy names of the settings in their order.
    #[must_use]
    pub fn policy_names(&self) -> Vec<&str> {
        policy_names(&self.settings)
    }

    /// Returns for each policy the settings that differ from the first policy.
    ///
    /// A key is the path of the setting, for example `item_settings.safety_stock_days`.
    /// The name is not a difference, and "90.0" and "90" are the same decimal. The entry of the first policy is empty.
    /// The stored settings must have all values, because a default that is not
    /// stored has the value null here.
    #[must_use]
    pub fn policy_changes(&self) -> Vec<BTreeMap<String, &Value>> {
        policy_changes(&self.settings)
    }

    /// Returns the paths of the settings that are not the same in all policies.
    #[must_use]
    pub fn varied(&self) -> BTreeSet<String> {
        let changes = self.policy_changes().into_iter();
        changes.flat_map(BTreeMap::into_keys).collect()
    }
}

/// Does the work of [RunRecord::policy_changes] for settings without a run.
pub(crate) fn policy_changes(settings: &Value) -> Vec<BTreeMap<String, &Value>> {
    let policies: Vec<_> = policies(settings).map(paths).collect();
    differences(&policies)
}

/// Returns what differs from the first entry. The entry of the first one is empty.
pub(crate) fn differences<'a>(
    entries: &[BTreeMap<String, &'a Value>],
) -> Vec<BTreeMap<String, &'a Value>> {
    let Some(first) = entries.first() else {
        return Vec::new();
    };
    let of = |entry: &BTreeMap<String, &'a Value>| {
        let names = first.keys().chain(entry.keys());
        names
            .filter(|name| !same_value(entry.get(*name).copied(), first.get(*name).copied()))
            .map(|name| {
                let value = entry.get(name).copied();
                (name.clone(), value.unwrap_or(&Value::Null))
            })
            .collect()
    };
    entries.iter().map(of).collect()
}

// Every setting except the name. Each item setting is one path with its complete value.
fn paths(policy: &Map<String, Value>) -> BTreeMap<String, &Value> {
    let mut paths = BTreeMap::new();
    for (name, value) in policy.iter().filter(|(name, _)| *name != "name") {
        match value.as_object().filter(|_| name == "item_settings") {
            Some(items) => {
                let items = items.iter();
                paths.extend(items.map(|(item, value)| (format!("{name}.{item}"), value)));
            }
            None => {
                paths.insert(name.clone(), value);
            }
        }
    }
    paths
}

pub(crate) fn policy_names(settings: &Value) -> Vec<&str> {
    policies(settings)
        .filter_map(|policy| policy.get("name")?.as_str())
        .collect()
}

fn policies(settings: &Value) -> impl Iterator<Item = &Map<String, Value>> {
    let policies = settings.get("policies").and_then(Value::as_array);
    policies.into_iter().flatten().filter_map(Value::as_object)
}

// A decimal is stored as a text that keeps its decimal places.
fn same_value(one: Option<&Value>, other: Option<&Value>) -> bool {
    if let (Some(Value::Object(one)), Some(Value::Object(other))) = (one, other) {
        let mut names = one.keys().chain(other.keys());
        return names.all(|name| same_value(one.get(name), other.get(name)));
    }
    let decimal = |value: Option<&Value>| value?.as_str()?.parse::<Decimal>().ok();
    match (decimal(one), decimal(other)) {
        (Some(one), Some(other)) => one == other,
        _ => one == other,
    }
}

/// The first sort key of a list of runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunSort {
    /// The start of the run.
    StartedAt,
    /// The state of the run as text. Runs with the same state have the newest first.
    Status,
}

/// Which runs [list_runs] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListOptions {
    /// Only runs in this state, or all runs.
    pub status: Option<RunStatus>,
    /// The value that sorts the list.
    pub sort: RunSort,
    /// Whether the highest value comes first.
    pub descending: bool,
    /// Highest number of runs in the answer.
    pub limit: u32,
    /// Number of runs to skip.
    pub offset: u32,
}

/// One page of runs.
#[derive(Debug, Clone, PartialEq)]
pub struct RunList {
    /// Number of runs that match the state, on all pages.
    pub total: u64,
    /// The runs of this page.
    pub runs: Vec<RunRecord>,
}

/// Reads one page of runs in a fixed order.
///
/// # Errors
///
/// Returns an error for a database failure.
pub async fn list_runs(pool: &PgPool, options: &ListOptions) -> Result<RunList, Error> {
    // The total and the page must come from the same state of the database.
    let mut tx = pool.begin_with(READ_ONLY).await?;
    let total: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sim_run WHERE $1::text IS NULL OR status = $1")
            .bind(options.status)
            .fetch_one(&mut *tx)
            .await?;
    let direction = if options.descending { "DESC" } else { "ASC" };
    let order = match options.sort {
        RunSort::StartedAt => format!("started_at {direction}, id {direction}"),
        RunSort::Status => format!("status {direction}, started_at DESC, id DESC"),
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM sim_run WHERE $1::text IS NULL OR status = $1
         ORDER BY {order} LIMIT $2 OFFSET $3"
    )))
    .bind(options.status)
    .bind(i64::from(options.limit))
    .bind(i64::from(options.offset))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(RunList {
        total: u64::try_from(total).map_err(decode)?,
        runs: rows.iter().map(run_record).collect::<sqlx::Result<_>>()?,
    })
}

/// Reads one run without its values.
///
/// This stays fast for a run with many trials. Use it to see the progress.
///
/// # Errors
///
/// Returns [an unknown run](Error::is_unknown_run) if there is no such run,
/// or an error for a database failure.
pub async fn read_record(pool: &PgPool, id: Uuid) -> Result<RunRecord, Error> {
    record(&mut *pool.acquire().await?, id).await
}

pub(crate) async fn record(db: &mut PgConnection, id: Uuid) -> Result<RunRecord, Error> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {RUN_COLUMNS} FROM sim_run WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| error::unknown_run(id))?;
    Ok(run_record(&row)?)
}

/// Reads one run with the values of its trials.
///
/// The item costs are not part of the answer, because a run can have many.
/// Read them from `sim_item_cost`.
///
/// # Errors
///
/// Returns [an unknown run](Error::is_unknown_run) if there is no such run,
/// or an error for a database failure.
pub async fn read_run(pool: &PgPool, id: Uuid) -> Result<StoredRun, Error> {
    // The status and the rows must come from the same state of the database.
    let mut tx = pool.begin_with(READ_ONLY).await?;
    let record = record(&mut tx, id).await?;
    let results = if record.status == RunStatus::Completed {
        use crate::metric::compare::{MAX_ROWS, too_many_rows};
        let large: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM sim_result WHERE sim_run_id = $1 OFFSET $2 LIMIT 1)",
        )
        .bind(id)
        .bind(i64::try_from(MAX_ROWS).unwrap_or(i64::MAX))
        .fetch_one(&mut *tx)
        .await?;
        if large {
            return Err(too_many_rows(format!(
                "The report has more than {MAX_ROWS} trial rows. Read sim_result in pages or select metrics."
            )));
        }
        let ends = cases::read(&mut tx, id).await?;
        let rows = sqlx::query(
            "SELECT *, work_centers::text AS work_center_text FROM sim_result
             WHERE sim_run_id = $1 ORDER BY policy_number, condition_number, trial",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        Some(case_trials(&record, ends, &rows)?)
    } else {
        None
    };
    tx.commit().await?;
    Ok(StoredRun { record, results })
}

/// The numbers of a case in the result tables, both from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CaseNumbers {
    pub(crate) policy: u32,
    pub(crate) condition: u32,
}

// Every value of a trial without its work centers, which can be much larger.
const TRIAL_COLUMNS: &str = "trial, lines_due, lines_on_time, lines_late, lines_not_shipped,
    average_days_late, max_days_late, average_age_not_shipped, extra_days,
    purchased_value_avg, purchased_value_max, assembly_value_avg, assembly_value_max,
    finished_value_avg, finished_value_max, stock_value_avg, stock_value_max,
    wip_value_avg, wip_value_max, transit_value_avg, transit_value_max,
    processing_value_avg, processing_value_max, setup_hours, run_hours, stop_hours,
    stop_open_hours, output_standard_cost, job_cost_at_standard, cause_lot_size, cause_run_time, cause_material,
    cause_scrap, cause_source, cause_source_received, loss_value,
    scrapped_value, reduced_orders";

/// Reads the values of some trials of a case by their number.
///
/// A trial without a row is absent. Without `work_centers`, their list is empty.
pub(crate) async fn read_trials(
    db: &mut PgConnection,
    id: Uuid,
    case: CaseNumbers,
    trials: &[u32],
    work_centers: bool,
) -> Result<BTreeMap<u32, TrialValues>, Error> {
    let work_centers = if work_centers { "work_centers" } else { "'[]'" };
    let trials: Vec<_> = trials.iter().copied().map(i64::from).collect();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {TRIAL_COLUMNS}, {work_centers}::text AS work_center_text FROM sim_result
         WHERE sim_run_id = $1 AND policy_number = $2 AND condition_number = $3 AND trial = ANY($4)"
    )))
    .bind(id)
    .bind(i64::from(case.policy))
    .bind(i64::from(case.condition))
    .bind(trials)
    .fetch_all(db)
    .await?;
    let rows = rows.iter();
    let rows = rows.map(|row| Ok((count(row, "trial")?, trial_values(row)?)));
    Ok(rows.collect::<sqlx::Result<_>>()?)
}

fn run_record(row: &PgRow) -> sqlx::Result<RunRecord> {
    let settings: String = row.try_get("settings")?;
    let warnings: Option<String> = row.try_get("warnings")?;
    let warnings = warnings.map(|text| serde_json::from_str(&text)).transpose();
    let start_data: Option<String> = row.try_get("start_data")?;
    let start_data = start_data.map(|text| serde_json::from_str(&text));
    let start_data = start_data.transpose();
    let mut settings: Value = serde_json::from_str(&settings).map_err(decode)?;
    if let Some(fields) = settings.as_object_mut() {
        fields
            .entry("sales_date")
            .or_insert_with(|| Value::from("promised"));
    }
    Ok(RunRecord {
        id: row.try_get("id")?,
        engine_version: row.try_get("engine_version")?,
        settings,
        status: row.try_get("status")?,
        trials_total: count(row, "trials_total")?,
        trials_done: count(row, "trials_done")?,
        replans_total: count(row, "replans_total")?,
        replans_done: count(row, "replans_done")?,
        started_at: row.try_get("started_at")?,
        heartbeat_at: row.try_get("heartbeat_at")?,
        cancel_requested_at: row.try_get("cancel_requested_at")?,
        completed_at: row.try_get("completed_at")?,
        error_message: row.try_get("error_message")?,
        warnings: warnings.map_err(decode)?,
        calculation_started_at: row.try_get("calculation_started_at")?,
        seconds_per_replan: row.try_get("seconds_per_replan")?,
        open_replans: row
            .try_get::<Option<i32>, _>("open_replans")?
            .map(u32::try_from)
            .transpose()
            .map_err(decode)?,
        start_data: start_data.map_err(decode)?,
        failed_cases: count(row, "failed_cases")?,
    })
}

fn case_trials(
    record: &RunRecord,
    ends: Vec<cases::CaseEnd>,
    rows: &[PgRow],
) -> Result<Vec<CaseTrials>, Error> {
    let mut trials: BTreeMap<Case, Vec<TrialValues>> = BTreeMap::new();
    for row in rows {
        let position = |name| Ok::<_, sqlx::Error>(count(row, name)?.saturating_sub(1));
        let case = Case {
            policy: usize::try_from(position("policy_number")?).map_err(decode)?,
            condition: usize::try_from(position("condition_number")?).map_err(decode)?,
        };
        trials.entry(case).or_default().push(trial_values(row)?);
    }
    // A run from before the table of the cases has only completed ones.
    let ends = if ends.is_empty() {
        let known = trials.keys().map(|case| cases::CaseEnd {
            case: *case,
            failure: None,
            item_changes: Vec::new(),
        });
        known.collect()
    } else {
        ends
    };
    // A failed case has no rows, so the names come from the settings.
    let (policies, conditions) = (record.policy_names(), record.conditions());
    let name = |found: Option<&str>| found.unwrap_or_default().to_owned();
    let cases = ends.into_iter().map(|end| CaseTrials {
        case: end.case,
        policy: name(policies.get(end.case.policy).copied()),
        condition: name(conditions.get(end.case.condition).map(|row| &*row.name)),
        outcome: match end.failure {
            Some(message) => Err(message),
            None => Ok(trials.remove(&end.case).unwrap_or_default()),
        },
        item_changes: end.item_changes,
    });
    let cases: Vec<_> = cases.collect();
    // The report depends on the rules that the stored result had.
    validate_cases(&cases)?;
    Ok(cases)
}

fn trial_values(row: &PgRow) -> sqlx::Result<TrialValues> {
    let value = |name: &str| row.try_get::<Decimal, _>(name);
    let work_centers: String = row.try_get("work_center_text")?;
    let work_centers: Vec<WorkCenterHours> = serde_json::from_str(&work_centers).map_err(decode)?;
    Ok(TrialValues {
        lines_due: count(row, "lines_due")?,
        lines_on_time: count(row, "lines_on_time")?,
        lines_late: count(row, "lines_late")?,
        lines_not_shipped: count(row, "lines_not_shipped")?,
        average_days_late: row.try_get("average_days_late")?,
        max_days_late: row
            .try_get::<Option<i32>, _>("max_days_late")?
            .map(u32::try_from)
            .transpose()
            .map_err(decode)?,
        average_age_not_shipped: row.try_get("average_age_not_shipped")?,
        extra_days: row
            .try_get::<Option<i32>, _>("extra_days")?
            .map(u32::try_from)
            .transpose()
            .map_err(decode)?,
        purchased_value_avg: value("purchased_value_avg")?,
        purchased_value_max: value("purchased_value_max")?,
        assembly_value_avg: value("assembly_value_avg")?,
        assembly_value_max: value("assembly_value_max")?,
        finished_value_avg: value("finished_value_avg")?,
        finished_value_max: value("finished_value_max")?,
        stock_value_avg: value("stock_value_avg")?,
        stock_value_max: value("stock_value_max")?,
        wip_value_avg: value("wip_value_avg")?,
        wip_value_max: value("wip_value_max")?,
        transit_value_avg: value("transit_value_avg")?,
        transit_value_max: value("transit_value_max")?,
        processing_value_avg: value("processing_value_avg")?,
        processing_value_max: value("processing_value_max")?,
        setup_hours: value("setup_hours")?,
        run_hours: value("run_hours")?,
        stop_hours: value("stop_hours")?,
        stop_open_hours: row.try_get("stop_open_hours")?,
        work_centers,
        output_standard_cost: value("output_standard_cost")?,
        job_cost_at_standard: value("job_cost_at_standard")?,
        cause_lot_size: value("cause_lot_size")?,
        cause_run_time: value("cause_run_time")?,
        cause_material: value("cause_material")?,
        cause_scrap: value("cause_scrap")?,
        cause_source: value("cause_source")?,
        cause_source_received: value("cause_source_received")?,
        loss_value: value("loss_value")?,
        scrapped_value: row.try_get("scrapped_value")?,
        reduced_orders: row
            .try_get::<Option<i32>, _>("reduced_orders")?
            .map(u32::try_from)
            .transpose()
            .map_err(decode)?,
    })
}

fn count(row: &PgRow, name: &str) -> sqlx::Result<u32> {
    u32::try_from(row.try_get::<i32, _>(name)?).map_err(decode)
}

pub(crate) fn decode(source: impl std::error::Error + Send + Sync + 'static) -> sqlx::Error {
    sqlx::Error::Decode(Box::new(source))
}

/// Rows of a valid result. The small tables are ready before the transaction starts.
///
/// The charts can have a hundred megabytes of JSON, so [charts::insert] makes
/// one document at a time.
pub(crate) struct Rows<'a> {
    run_id: Uuid,
    cases: Vec<String>,
    trials: Vec<String>,
    item_costs: Vec<String>,
    charts: &'a Charts,
    /// Texts about the results that the warnings of the run get.
    warnings: Vec<String>,
}

// The keys of both rows are the column names of their tables.
#[derive(Serialize)]
struct TrialRow<'a> {
    sim_run_id: &'a str,
    condition_number: u32,
    condition_name: &'a str,
    policy_number: u32,
    policy_name: &'a str,
    trial: usize,
    #[serde(flatten)]
    values: TrialValues,
}

// The work centers are JSON, where no column type rounds a number.
fn stored(values: &TrialValues) -> TrialValues {
    let mut values = values.clone();
    let number = |value: Decimal| round_stored(value).normalize();
    for hours in &mut values.work_centers {
        hours.setup_hours = number(hours.setup_hours);
        hours.run_hours = number(hours.run_hours);
        hours.stop_hours = number(hours.stop_hours);
        hours.stop_open_hours = hours.stop_open_hours.map(number);
        hours.open_hours = number(hours.open_hours);
        hours.load_pct = hours.load_pct.map(number);
    }
    values
}

#[derive(Serialize)]
struct ItemRow<'a> {
    sim_run_id: &'a str,
    condition_name: &'a str,
    policy_name: &'a str,
    #[serde(flatten)]
    cost: &'a ItemCost,
}

/// Makes the rows of a result. `messages` has the readable text of each failed case.
pub(crate) fn rows<'a>(
    run_id: Uuid,
    result: &'a SimulationResult,
    messages: &BTreeMap<Case, String>,
) -> Result<Rows<'a>, Error> {
    validate(result)?;
    let warnings = [result.warnings.clone(), open_line_warnings(&result.cases)].concat();
    documents_of(run_id, result, messages, warnings)
}

pub(crate) fn documents_of<'a>(
    run_id: Uuid,
    result: &'a SimulationResult,
    messages: &BTreeMap<Case, String>,
    warnings: Vec<String>,
) -> Result<Rows<'a>, Error> {
    charts::check_ids(&result.charts)?;
    let sim_run_id = &run_id.to_string();
    let mut trials = Vec::new();
    for case in &result.cases {
        let (policy_number, condition_number) = case.case.numbers();
        for (trial, values) in case.trials().iter().enumerate() {
            for hours in &values.work_centers {
                check_id("work_center_id", &hours.work_center_id.0)?;
            }
            trials.push(TrialRow {
                sim_run_id,
                condition_number,
                condition_name: &case.condition,
                policy_number,
                policy_name: &case.policy,
                trial: trial + 1,
                values: stored(values),
            });
        }
    }
    let cases = result.cases.iter();
    let names: BTreeMap<_, _> = cases
        .map(|case| (case.case.numbers(), (&*case.policy, &*case.condition)))
        .collect();
    let mut item_costs = Vec::new();
    for cost in &result.item_costs {
        check_id("item_id", &cost.item_id.0)?;
        check_id("site_location_id", &cost.site_location_id.0)?;
        // validate refused a number without a completed case.
        let (policy_name, condition_name) = names[&(cost.policy_number, cost.condition_number)];
        item_costs.push(ItemRow {
            sim_run_id,
            condition_name,
            policy_name,
            cost,
        });
    }
    let ends = result.cases.iter();
    let ends: Vec<_> = ends
        .map(|case| cases::row(sim_run_id, case, messages))
        .collect();
    Ok(Rows {
        run_id,
        charts: &result.charts,
        cases: documents(&ends, TRIALS_PER_INSERT)?,
        trials: documents(&trials, TRIALS_PER_INSERT)?,
        item_costs: documents(&item_costs, ITEMS_PER_INSERT)?,
        warnings,
    })
}

pub(crate) fn check_id(name: &'static str, id: &str) -> Result<(), Error> {
    match Uuid::try_parse(id) {
        Ok(_) => Ok(()),
        Err(_) => Err(error::invalid_id(name, id)),
    }
}

fn documents(rows: &[impl Serialize], limit: usize) -> Result<Vec<String>, Error> {
    rows.chunks(limit)
        .map(serde_json::to_string)
        .collect::<Result<_, _>>()
        .map_err(|source| sqlx::Error::Encode(Box::new(source)).into())
}

impl Rows<'_> {
    /// Inserts all rows and adds the warnings about them to the run.
    ///
    /// A numeric column rounds half-up to six places.
    pub(crate) async fn insert(&self, db: &mut PgConnection) -> sqlx::Result<()> {
        for (sql, documents) in [
            (
                "INSERT INTO sim_case
                 SELECT * FROM jsonb_populate_recordset(NULL::sim_case, $1::text::jsonb)",
                &self.cases,
            ),
            (
                "INSERT INTO sim_result
                 SELECT * FROM jsonb_populate_recordset(NULL::sim_result, $1::text::jsonb)",
                &self.trials,
            ),
            (
                // cost_difference is a generated column and takes no value.
                "INSERT INTO sim_item_cost
                     (sim_run_id, policy_number, policy_name, condition_number, condition_name,
                      item_id, site_location_id, units,
                      standard_cost, run_cost, cause_lot_size, cause_run_time, cause_material,
                      cause_scrap, cause_source, cause_parts_cost)
                 SELECT sim_run_id, policy_number, policy_name, condition_number, condition_name,
                        item_id, site_location_id, units,
                        standard_cost, run_cost, cause_lot_size, cause_run_time, cause_material,
                        cause_scrap, cause_source, cause_parts_cost
                 FROM jsonb_populate_recordset(NULL::sim_item_cost, $1::text::jsonb)",
                &self.item_costs,
            ),
        ] {
            for document in documents {
                sqlx::query(sql).bind(document).execute(&mut *db).await?;
            }
        }
        add_warnings(db, self.run_id, &self.warnings).await?;
        charts::insert(db, self.run_id, self.charts).await
    }
}

pub(crate) async fn add_warnings(
    db: &mut PgConnection,
    id: Uuid,
    warnings: &[String],
) -> sqlx::Result<()> {
    if !warnings.is_empty() {
        sqlx::query(
            "UPDATE sim_run SET warnings = coalesce(warnings, '[]') || $2::text::jsonb
                 WHERE id = $1",
        )
        .bind(id)
        .bind(json!(warnings).to_string())
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}
