//! Start, list, detail, cancel, delete and metrics of factory simulations.
pub(crate) mod data_set;
pub(crate) mod item_check;
pub(crate) mod metric;

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
};

use axum::{
    Extension, Json,
    extract::{Path, Query, State, rejection::PathRejection},
    http::{StatusCode, Uri},
};
use chrono::{DateTime, SecondsFormat, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sim_core::report::{CaseReport, CaseStatistics, ExtraDays, Statistic, report};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{ListOptions, MAX_DELETED_RUNS, RunRecord, RunSort, RunStatus, TestRequest};

use crate::{
    actions::{action, decimal_string},
    clear,
    error::{Error, JsonBody},
};

const DEFAULT_LIMIT: u32 = 100;
const MAX_LIMIT: u32 = 1000;
// A page shows one or two runs at a time. The reports of a run can have several megabytes.
const KEPT_RUNS: usize = 8;

impl From<wamn_sim::Error> for Error {
    fn from(error: wamn_sim::Error) -> Self {
        let refused = |title: &str, count: usize, noun: &str, errors: Value| {
            let ending = if count == 1 { "" } else { "s" };
            Self::with_details(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{title} {count} {noun}{ending}."),
                json!({"errors":errors}),
            )
        };
        if error.is_invalid_settings() {
            let faults = error.setting_faults();
            let errors = faults
                .iter()
                .map(|fault| json!({"code":fault.code,"field":fault.field,"message":fault.message}))
                .collect();
            refused("The settings have", faults.len(), "error", errors)
        } else if error.is_unsupported_data() {
            let problems = error.data_problems();
            let title = "The simulation cannot start. The data has";
            refused(title, problems.len(), "problem", json!(problems))
        } else if error.is_not_completed() {
            Self::new(StatusCode::CONFLICT, "A test needs a completed simulation.")
        } else if error.is_run_in_progress() {
            Self::with_details(
                StatusCode::CONFLICT,
                "Another simulation runs in this database.",
                json!({"run_id":error.running_run().map(|id| id.to_string())}),
            )
        } else if let Some((id, status)) = error.ended_run() {
            Self::with_details(
                StatusCode::CONFLICT,
                format!(
                    "The simulation has already ended. Its status is {}.",
                    status.name()
                ),
                json!({"run_id":id.to_string(),"status":status}),
            )
        } else if error.is_too_many_runs() {
            Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Send at most {MAX_DELETED_RUNS} different run IDs."),
            )
        } else if !error.refused_runs().is_empty() {
            let ids: Vec<_> = error.refused_runs().iter().map(Uuid::to_string).collect();
            let (status, one, several, advice) = if error.is_run_still_running() {
                (
                    StatusCode::CONFLICT,
                    "is",
                    "are",
                    " running. Cancel it first.",
                )
            } else {
                (StatusCode::NOT_FOUND, "does", "do", " not exist.")
            };
            let verb = if ids.len() == 1 { one } else { several };
            Self::with_details(
                status,
                format!(
                    "{} of the simulations {verb}{advice} Nothing was deleted.",
                    ids.len()
                ),
                json!({"run_ids":ids}),
            )
        } else if error.is_unknown_run() {
            Self::new(StatusCode::NOT_FOUND, "Unknown run.")
        } else if error.is_invalid_metric_request() {
            let faults = error.metric_faults();
            refused("The request has", faults.len(), "error", json!(faults))
        } else if error.is_invalid_data_set() {
            let text = error.to_string();
            let text = text.lines().next().unwrap_or_default();
            Self::new(StatusCode::UNPROCESSABLE_ENTITY, text)
        } else if error.is_data_set_name_taken() {
            Self::new(
                StatusCode::CONFLICT,
                "A data set with this name exists. Use another name.",
            )
        } else if error.is_unknown_data_set() {
            Self::new(
                StatusCode::NOT_FOUND,
                "Unknown data set. Nothing was deleted.",
            )
        } else if let Some(status) = error.run_without_results() {
            Self::new(StatusCode::CONFLICT, wamn_sim::metric::status_text(status))
        } else {
            Self::from_source(error)
        }
    }
}

/// News of a simulation that works after its answer.
#[derive(Debug, Clone, Copy)]
pub enum RunEvent<'a> {
    /// A fact about the start data that does not prevent the run.
    Warning(&'a str),
    /// The run ended without results.
    Failure(&'a wamn_sim::Error),
    /// The run ended because somebody canceled it.
    Canceled,
}

/// Receives the news of each simulation with its run ID.
///
/// Add it to the router as an [Extension]. Without it, the news is only in the
/// row of the run, if the run could store it.
pub type RunObserver = fn(Uuid, RunEvent<'_>);

pub(crate) async fn run(
    State(pool): State<PgPool>,
    observer: Option<Extension<RunObserver>>,
    JsonBody(document): JsonBody<Value>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let settings = wamn_sim::parse_settings(&document)?;
    accept(observer, async move {
        wamn_sim::start_run(&pool, settings).await
    })
    .await
}

/// Starts a run and calculates it in the background.
async fn accept(
    observer: Option<Extension<RunObserver>>,
    start: impl Future<Output = Result<wamn_sim::StartedRun, wamn_sim::Error>> + Send + 'static,
) -> Result<(StatusCode, Json<Value>), Error> {
    // A client that disconnects must not stop the run between its admission and its work.
    let answer = action(async move {
        let run = start.await?;
        let id = run.run_id();
        let answer = started(&run);
        let report = move |event: RunEvent<'_>| {
            if let Some(Extension(observe)) = observer {
                observe(id, event);
            }
        };
        tokio::spawn(async move {
            let warned = |warnings: &[String]| {
                for warning in warnings {
                    report(RunEvent::Warning(warning));
                }
            };
            match run.complete(warned).await {
                Ok(()) => {}
                Err(error) if error.is_run_canceled() => report(RunEvent::Canceled),
                Err(error) => report(RunEvent::Failure(&error)),
            }
        });
        Ok::<_, wamn_sim::Error>(answer)
    })
    .await?;
    Ok((StatusCode::ACCEPTED, Json(answer)))
}

/// Starts a test of changes for single items of a completed run.
pub(crate) async fn test(
    State(pool): State<PgPool>,
    observer: Option<Extension<RunObserver>>,
    path: Result<Path<String>, PathRejection>,
    JsonBody(request): JsonBody<TestRequest>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let first = run_id(path)?;
    let (status, Json(mut answer)) = accept(observer, async move {
        wamn_sim::start_test(&pool, first, &request).await
    })
    .await?;
    answer["first_run_id"] = json!(first.to_string());
    Ok((status, Json(answer)))
}

/// Tells what a start of this test would do, with the estimated time.
pub(crate) async fn check_test(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    JsonBody(request): JsonBody<TestRequest>,
) -> Result<Json<Value>, Error> {
    let first = run_id(path)?;
    let answer = wamn_sim::check_test(&pool, first, &request).await?;
    Ok(Json(json!(answer)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TestParameters {
    holding_cost_pct: Option<String>,
}

/// Holding cost of a test that names none, in percent of the stock value for one year.
const HOLDING_COST_PCT: u32 = 20;

/// Reads the results of a test against its policy without a change.
pub(crate) async fn test_result(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Json<Value>, Error> {
    let id = run_id(path)?;
    let Query(params) =
        Query::<TestParameters>::try_from_uri(&uri).map_err(|_| invalid("holding_cost_pct"))?;
    let percent = match params.holding_cost_pct {
        None => HOLDING_COST_PCT.into(),
        Some(text) => decimal_string(&text)
            .filter(|percent| (Decimal::ZERO..=Decimal::ONE_THOUSAND).contains(percent))
            .ok_or_else(|| invalid("holding_cost_pct"))?,
    };
    let result = wamn_sim::read_test(&pool, id, percent).await?;
    Ok(Json(json!(result)))
}

/// Tells what a start with these settings would do.
///
/// The work ends if the client leaves, so this must not run as an action. It also ends if
/// somebody deletes the data.
pub(crate) async fn check(
    State(pool): State<PgPool>,
    JsonBody(document): JsonBody<Value>,
) -> Result<Json<Value>, Error> {
    if !document.is_object() {
        return Err(Error::bad_request());
    }
    tokio::select! {
        answer = wamn_sim::check_settings(&pool, &document) => Ok(Json(json!(answer?))),
        () = clear::requested(&pool) => Err(Error::new(
            StatusCode::CONFLICT,
            "The data is being deleted. Check again in a moment.",
        )),
    }
}

pub(crate) async fn settings(State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    Ok(Json(wamn_sim::setting_list(&pool).await?))
}

// The size of the run, because the start can make more entries than the request has.
fn started(run: &wamn_sim::StartedRun) -> Value {
    let settings = run.settings();
    let start = &settings.run;
    let left_out = settings.generated_from.as_ref();
    let left_out = left_out.and_then(|from| from["left_out"].as_u64());
    json!({
        "run_id":run.run_id().to_string(),"status":"running",
        "policies":settings.run.policies.len(),
        "conditions":settings.run.conditions.len(),
        "left_out":left_out.unwrap_or(0),
        "days":settings.run.days,"warm_up_days":settings.run.warm_up_days,
        "orders_from":start.orders_from,"stock_from":start.effective_stock_from(),
        "start_preset":start.start_preset
    })
}

fn run_id(path: Result<Path<String>, PathRejection>) -> Result<Uuid, Error> {
    path.ok()
        .and_then(|Path(id)| Uuid::parse_str(&id).ok())
        .ok_or_else(|| Error::new(StatusCode::BAD_REQUEST, "Invalid run id."))
}

/// Stores the request to stop a run. Any process can own the run.
pub(crate) async fn cancel(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let id = run_id(path)?;
    let status = action(async move { wamn_sim::cancel_run(&pool, id).await }).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"run_id":id.to_string(),"status":status})),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    ids: Vec<String>,
}

pub(crate) async fn delete(
    State(pool): State<PgPool>,
    JsonBody(Selection { ids }): JsonBody<Selection>,
) -> Result<Json<Value>, Error> {
    let ids: Vec<Uuid> = ids
        .iter()
        .map(|id| Uuid::parse_str(id))
        .collect::<Result<_, _>>()
        .map_err(|_| Error::bad_request())?;
    if ids.is_empty() {
        return Err(Error::bad_request());
    }
    // The delete of a large run can take longer than the client waits.
    let deleted = action(async move { wamn_sim::delete_runs(&pool, &ids).await }).await?;
    Ok(Json(json!({"deleted":deleted})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Parameters {
    status: Option<String>,
    sort: Option<String>,
    limit: Option<String>,
    offset: Option<String>,
}

fn invalid(name: &str) -> Error {
    Error::new(
        StatusCode::BAD_REQUEST,
        format!("Invalid parameter {name}."),
    )
}

fn options(uri: &Uri) -> Result<ListOptions, Error> {
    let Query(params) = Query::<Parameters>::try_from_uri(uri)
        .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "Invalid query parameters."))?;
    let status = match params.status.as_deref() {
        None => None,
        Some("running") => Some(RunStatus::Running),
        Some("completed") => Some(RunStatus::Completed),
        Some("failed") => Some(RunStatus::Failed),
        Some("canceled") => Some(RunStatus::Canceled),
        Some(_) => return Err(invalid("status")),
    };
    let (sort, descending) = match params.sort.as_deref() {
        None | Some("-started_at") => (RunSort::StartedAt, true),
        Some("started_at") => (RunSort::StartedAt, false),
        Some("status") => (RunSort::Status, false),
        Some("-status") => (RunSort::Status, true),
        Some(_) => return Err(invalid("sort")),
    };
    let number = |text: &Option<String>, name: &str, default| {
        text.as_ref()
            .map_or(Ok(default), |text| text.parse())
            .map_err(|_| invalid(name))
    };
    let limit = number(&params.limit, "limit", DEFAULT_LIMIT)?;
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(invalid("limit"));
    }
    Ok(ListOptions {
        status,
        sort,
        descending,
        limit,
        offset: number(&params.offset, "offset", 0)?,
    })
}

pub(crate) async fn list(State(pool): State<PgPool>, uri: Uri) -> Result<Json<Value>, Error> {
    let list = wamn_sim::list_runs(&pool, &options(&uri)?).await?;
    let runs: Vec<_> = list
        .runs
        .iter()
        .map(|record| {
            let mut run = summary(record);
            run.insert("policies".into(), json!(record.policy_names()));
            let conditions = record.conditions().into_iter();
            let conditions: Vec<_> = conditions.map(|condition| condition.name).collect();
            run.insert("conditions".into(), json!(conditions));
            run
        })
        .collect();
    Ok(Json(json!({"simulations":runs,"total":list.total})))
}

pub(crate) fn time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

// The list and the detail share these fields.
fn summary(record: &RunRecord) -> Map<String, Value> {
    let settings = &record.settings;
    // Errors of the libraries can append a backtrace after the first line.
    let message = record
        .error_message
        .as_ref()
        .map(|text| text.lines().next().unwrap_or_default());
    [
        ("id", json!(record.id.to_string())),
        ("status", json!(record.status)),
        ("note", json!(record.note())),
        ("started_at", json!(time(record.started_at))),
        ("heartbeat_at", json!(time(record.heartbeat_at))),
        (
            "cancel_requested_at",
            json!(record.cancel_requested_at.map(time)),
        ),
        ("completed_at", json!(record.completed_at.map(time))),
        ("error_message", json!(message)),
        ("engine_version", json!(record.engine_version)),
        ("trials_total", json!(record.trials_total)),
        ("trials_done", json!(record.trials_done)),
        ("replans_total", json!(record.replans_total)),
        ("replans_done", json!(record.replans_done)),
        (
            "remaining_seconds",
            json!(record.remaining_seconds(Utc::now())),
        ),
        ("failed_cases", json!(record.failed_cases)),
        ("start_date", settings["start_date"].clone()),
        ("counted_from", settings["counted_from"].clone()),
        ("end_date", settings["end_date"].clone()),
        ("timezone", settings["timezone"].clone()),
        ("warm_up_days", settings["warm_up_days"].clone()),
        ("days", settings["days"].clone()),
        ("max_extra_days", settings["max_extra_days"].clone()),
        ("trials", settings["trials"].clone()),
        ("seed", settings["seed"].clone()),
        // Only a test of changes has one.
        ("first_run_id", settings["test"]["first_run_id"].clone()),
        // A run from before the data sets has no such setting.
        (
            "data_sets",
            json!(
                settings["data_sets"]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice)
            ),
        ),
    ]
    .into_iter()
    .chain(record.start_choices())
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

type Reports = Arc<Vec<CaseReport>>;

/// Reports of completed runs. Their results never change, so the trials are read once.
#[derive(Clone, Default, Debug)]
pub(crate) struct CompletedRuns(Arc<Mutex<VecDeque<(Uuid, Reports)>>>);

impl CompletedRuns {
    fn get(&self, id: Uuid) -> Option<Reports> {
        let runs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, reports) = runs.iter().find(|(run, _)| *run == id)?;
        Some(Arc::clone(reports))
    }

    fn keep(&self, id: Uuid, reports: Reports) {
        let mut runs = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Two requests can calculate the same reports.
        runs.retain(|(run, _)| *run != id);
        runs.truncate(KEPT_RUNS - 1);
        runs.push_front((id, reports));
    }
}

pub(crate) async fn detail(
    State(pool): State<PgPool>,
    Extension(completed): Extension<CompletedRuns>,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Value>, Error> {
    let id = run_id(path)?;
    // Someone can delete a run, so its row decides first.
    let record = wamn_sim::read_record(&pool, id).await?;
    if record.status != RunStatus::Completed {
        return Ok(Json(answer(&record, None, &BTreeMap::new())));
    }
    let reports = match completed.get(id) {
        Some(reports) => reports,
        None => {
            let stored = wamn_sim::read_run(&pool, id).await?;
            let reports = Arc::new(report(&stored.results.unwrap_or_default()));
            completed.keep(id, Arc::clone(&reports));
            reports
        }
    };
    // The catalog can change after the run, so its names are read for each answer.
    let centers = work_centers(&pool).await?;
    Ok(Json(answer(&record, Some(&reports), &centers)))
}

#[derive(sqlx::FromRow)]
struct WorkCenter {
    id: Uuid,
    number: String,
    name: String,
    site_location_id: Uuid,
    site: String,
}

async fn work_centers(pool: &PgPool) -> sqlx::Result<BTreeMap<String, WorkCenter>> {
    let rows: Vec<WorkCenter> = sqlx::query_as(
        "SELECT w.id, w.number, w.name, w.site_location_id, l.number AS site
         FROM work_center w JOIN location l ON l.id = w.site_location_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|center| (center.id.to_string(), center))
        .collect())
}

fn answer(
    record: &RunRecord,
    reports: Option<&[CaseReport]>,
    centers: &BTreeMap<String, WorkCenter>,
) -> Value {
    let mut settings = record.start_settings();
    // A run from before a setting has none. Its answer has the same form as every other.
    if let Some(fields) = settings.as_object_mut() {
        for (name, value) in record.start_choices() {
            fields.entry(name).or_insert(value);
        }
        for name in [
            "generated_orders",
            "generated_stock",
            "orders_data_set",
            "stock_data_set",
        ] {
            fields.entry(name).or_insert(Value::Null);
        }
    }
    let policies = settings.get_mut("policies").and_then(Value::as_array_mut);
    for policy in policies
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        policy.entry("item_settings").or_insert_with(|| json!({}));
    }
    let changes = record.policy_changes();
    let names = record.policy_names();
    let from_default = record.from_default();
    let policies: Vec<_> = names
        .iter()
        .zip(&changes)
        .zip(from_default)
        .enumerate()
        .map(|(index, ((name, changes), from_default))| {
            let mut own = settings["policies"][index].clone();
            if let Some(fields) = own.as_object_mut() {
                fields.remove("name");
            }
            let results = reports.into_iter().flatten();
            let results = results.filter(|row| row.case.policy == index);
            let results: Vec<_> = results.map(|report| result(report, centers)).collect();
            json!({
                "number":index + 1, "name":name, "settings":own, "changes":changes,
                "from_default":from_default, "results":results
            })
        })
        .collect();
    let conditions = record.conditions().into_iter();
    let conditions = conditions.zip(record.condition_changes()).zip(1..);
    let conditions: Vec<_> = conditions
        .map(|((condition, changes), number)| {
            json!({
                "number":number, "name":condition.name, "settings":condition.settings,
                "changes":changes, "event_variants":condition.event_variants
            })
        })
        .collect();
    let mut run = summary(record);
    run.insert("warnings".into(), json!(record.warnings));
    run.insert("left_out".into(), json!(record.left_out()));
    run.insert("varied".into(), json!(record.varied()));
    run.insert(
        "varied_conditions".into(),
        json!(record.varied_conditions()),
    );
    run.insert("generated_from".into(), record.generated_from().clone());
    run.insert("start_from_default".into(), record.start_from_default());
    run.insert("release".into(), json!(record.has_release_settings()));
    run.insert(
        "short_production".into(),
        json!(record.has_short_production()),
    );
    run.insert("settings".into(), settings);
    run.insert("conditions".into(), json!(conditions));
    run.insert("policies".into(), json!(policies));
    Value::Object(run)
}

/// The result of one policy in one condition.
fn result(report: &CaseReport, centers: &BTreeMap<String, WorkCenter>) -> Value {
    let completed = report.outcome.as_ref().ok();
    let failure = report.outcome.as_ref().err();
    // Errors of the libraries can append a backtrace after the first line.
    let message = failure.map(|text| text.lines().next().unwrap_or_default());
    json!({
        "condition_number":report.case.condition + 1,
        "status":if completed.is_some() { "completed" } else { "failed" },
        "error_message":message,
        "item_changes":report.item_changes,
        "values":completed.map(|result| statistics(&result.values)),
        "work_centers":completed.map(|result| hours(result, centers)),
        "extra_days":completed.and_then(|result| result.extra_days).map(extra_days),
        "compared_with_first":completed.and_then(|result| result.compared_with_first)
    })
}

fn statistics(values: &BTreeMap<&'static str, Statistic>) -> Map<String, Value> {
    values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), statistic(value)))
        .collect()
}

// A run from before the extra days has none.
fn extra_days(days: ExtraDays) -> Value {
    json!({
        "mean":days.mean.normalize().to_string(), "max":days.max,
        "open_lines_mean":days.open_lines_mean.normalize().to_string(),
        "open_lines_max":days.open_lines_max
    })
}

// All numbers of a statistic are decimal strings, as in the table reads.
fn statistic(statistic: &Statistic) -> Value {
    let text = |value: Option<Decimal>| value.map(|value| value.normalize().to_string());
    match *statistic {
        Statistic::Single { value } => json!({"value":text(value)}),
        Statistic::Several {
            mean,
            p10,
            p50,
            p90,
            trials_with_value,
        } => json!({
            "mean":text(mean), "p10":text(p10), "p50":text(p50), "p90":text(p90),
            "trials_with_value":trials_with_value
        }),
    }
}

fn hours(case: &CaseStatistics, centers: &BTreeMap<String, WorkCenter>) -> Vec<Value> {
    case.work_centers
        .iter()
        .map(|hours| {
            // Someone can delete a work center after the run.
            let center = centers.get(&hours.work_center_id.0);
            let mut entry = statistics(&hours.values);
            for (name, value) in [
                ("work_center_id", json!(hours.work_center_id.0)),
                ("number", json!(center.map(|c| &c.number))),
                ("name", json!(center.map(|c| &c.name))),
                (
                    "site_location_id",
                    json!(center.map(|c| c.site_location_id.to_string())),
                ),
                ("site", json!(center.map(|c| &c.site))),
            ] {
                entry.insert(name.into(), value);
            }
            Value::Object(entry)
        })
        .collect()
}
