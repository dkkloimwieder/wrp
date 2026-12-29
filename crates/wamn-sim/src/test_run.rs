//! A test of changes for single items and work centers, with the start of a completed run.
//!
//! The test has the same seed, trials, events, conditions and data setup as the first run. Its
//! first policy has no change. One policy follows for each change, and a last one has all
//! changes together.

use std::collections::BTreeSet;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sim_core::matrix::unique_name;
use sim_core::problems::holding_cost;
use sim_core::registry::{self, Place};
use sim_core::report::{Summary, differences};
use sim_core::result::{CaseTrials, TrialValues, round_stored};
use sim_core::settings::{Policy, SettingFault};
use sqlx::PgPool;
use uuid::Uuid;

use crate::check::check_after;
use crate::store::decode;
use crate::{
    CheckAnswer, Error, RunRecord, RunStatus, SimulationSettings, StartedRun, error,
    parse_settings, read_record, read_run,
};

/// The entries of the items and of the work centers in the policy that checks a request.
const ITEMS: &str = "policies[0].item_settings.items";
const CENTERS: &str = "policies[0].extra_hours";

/// The changes of a test.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestRequest {
    /// Number of the policy that the test starts from.
    pub policy: u32,
    /// Number of the only condition of the test. Absent means all conditions of the first run.
    #[serde(default)]
    pub condition: Option<u32>,
    /// The changes, in the form of the entries of `item_settings.items`, or a work center with
    /// `work_center`, `site` and `extra_hours`.
    pub items: Vec<Value>,
    /// A text for the list of runs.
    #[serde(default)]
    pub note: Option<String>,
}

fn invalid(field: &str, message: impl Into<String>) -> Error {
    error::invalid_settings(vec![SettingFault::new(field, message)])
}

/// Returns the entry of a work center as `extra_hours` of a policy has it. Absent for an item.
fn center(entry: &Map<String, Value>) -> Option<Map<String, Value>> {
    entry.contains_key("work_center").then(|| {
        let fields = entry.iter().map(|(key, value)| {
            let key = if key == "extra_hours" { "hours" } else { key };
            (key.to_owned(), value.clone())
        });
        fields.collect()
    })
}

/// Names a fault after the place of its entry in the request.
fn at_entry(mut fault: SettingFault, items: &[usize], centers: &[usize]) -> SettingFault {
    for (list, positions) in [(ITEMS, items), (CENTERS, centers)] {
        let Some(rest) = fault.field.strip_prefix(list) else {
            continue;
        };
        let rest = rest.strip_prefix('[').and_then(|rest| rest.split_once(']'));
        let Some((index, rest)) = rest else {
            continue;
        };
        let place = |index: &str| positions.get(index.parse::<usize>().ok()?);
        let Some(position) = place(index) else {
            continue;
        };
        let rest = if rest == ".hours" {
            ".extra_hours"
        } else {
            rest
        };
        let field = format!("items[{position}]{rest}");
        // The text of an equal entry ends with the number of the first one.
        if let Some((text, number)) = fault.message.rsplit_once("of entry ")
            && let Some(first) = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1))
            && let Some(first) = positions.get(first)
        {
            fault.message = format!("{text}of entry {}", first + 1);
        }
        fault.field = field;
        break;
    }
    fault
}

/// Puts an entry into the settings of a policy, over an old entry of the same place.
fn put(policy: &mut Value, entry: &Map<String, Value>) {
    if let Some(entry) = center(entry) {
        let same = |old: &Value| {
            old["work_center"] == entry["work_center"] && old["site"] == entry["site"]
        };
        if !policy["extra_hours"].is_array() {
            policy["extra_hours"] = json!([]);
        }
        if let Some(centers) = policy["extra_hours"].as_array_mut() {
            centers.retain(|old| !same(old));
            centers.push(Value::Object(entry));
        }
        return;
    }
    let settings = &mut policy["item_settings"];
    if !settings["items"].is_array() {
        settings["items"] = json!([]);
    }
    let same = |old: &Value| old["item"] == entry["item"] && old["site"] == entry["site"];
    let Some(items) = settings["items"].as_array_mut() else {
        return;
    };
    let Some(old) = items.iter_mut().find(|old| same(old)) else {
        items.push(Value::Object(entry.clone()));
        return;
    };
    let Some(old) = old.as_object_mut() else {
        return;
    };
    // The two forms of the safety stock exclude each other.
    let stock = ["safety_stock_qty", "safety_stock_days"];
    if stock.iter().any(|key| entry.contains_key(*key)) {
        old.retain(|key, _| !stock.contains(&key.as_str()));
    }
    old.extend(entry.clone());
}

/// Names the settings and the item of a change, or the work center and its hours.
fn name(entry: &Map<String, Value>) -> String {
    let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default();
    if entry.contains_key("work_center") {
        return format!(
            "Extra hours {} at {}: {}",
            text("work_center"),
            text("site"),
            text("extra_hours")
        );
    }
    let labels = entry.keys().filter_map(|key| {
        let setting = registry::setting(Place::ItemSettings, key)?;
        Some(setting.label)
    });
    let labels: Vec<_> = labels.collect();
    format!("{} {} at {}", labels.join(", "), text("item"), text("site"))
}

/// Keeps only one condition with its variant of each event.
fn keep_condition(document: &mut Value, stored: &Value, number: u32) -> Option<()> {
    let index = usize::try_from(number).ok()?.checked_sub(1)?;
    let row = stored["condition_matrix"].get(index)?;
    let entry = usize::try_from(row["condition"].as_u64()?).ok()?;
    let entry = stored["conditions"].get(entry.checked_sub(1)?)?.clone();
    document["conditions"] = json!([entry]);
    for (event, variants) in document["event_variants"].as_object_mut()? {
        let variant = row["event_variants"].get(event).and_then(Value::as_u64);
        let variant = variant.and_then(|number| usize::try_from(number).ok());
        let variant = variant.and_then(|number| variants.get(number.checked_sub(1)?));
        *variants = variant.map_or_else(|| json!([]), |variant| json!([variant]));
    }
    Some(())
}

#[test]
fn an_old_policy_keeps_its_work_dates_and_netting() {
    let mut p = json!({"name":"old"});
    keep_old_rules(&mut p).unwrap();
    assert_eq!(p["supply_links"], "fixed");
    assert_eq!(p["released_work_dates"], "planned");
    assert_eq!(p["combine_start"], "first_need");
    assert_eq!(p["open_order_tolerance_days"], 0);
    assert_eq!(p["capacity_period_days"], 1);
}

/// Writes the rules of an old policy into it. A start would fill in the defaults of a new run.
fn keep_old_rules(policy: &mut Value) -> Result<(), Error> {
    if policy.get("supply_links").is_none() {
        policy["supply_links"] = json!("fixed");
    }
    let old: Policy = serde_json::from_value(policy.clone()).map_err(decode)?;
    policy["released_work_dates"] = json!(
        old.released_work_dates
            .unwrap_or(sim_core::settings::ReleasedWorkDates::Planned)
    );
    policy["combine_start"] = json!(
        old.combine_start
            .unwrap_or(mrp_core::CombineStart::FirstNeed)
    );
    policy["open_order_tolerance_days"] = json!(old.open_order_tolerance_days.unwrap_or(Some(0)));
    policy["capacity_period_days"] = json!(old.capacity_period_days.unwrap_or(1));
    policy["schedule_days"] = json!(old.effective_schedule_days());
    policy["release_days"] = json!(old.effective_release_days());
    policy["allow_short_production"] = json!(old.effective_short_production());
    Ok(())
}

/// Returns the settings of a test. The faults name the entries as `items[0].order_early_days`.
fn document(mut first: Value, request: &TestRequest) -> Result<Value, Error> {
    let policies = first["policies"].as_array_mut();
    let position = usize::try_from(request.policy).ok();
    let position = position.and_then(|number| number.checked_sub(1));
    let base = policies
        .zip(position)
        .and_then(|(all, index)| all.get_mut(index));
    let Some(base) = base else {
        return Err(invalid("policy", "is not a policy of the first run"));
    };
    let changes = request.items.len();
    if changes == 0 {
        return Err(invalid("items", "must have at least 1 entry"));
    }
    // Count the base, each change and the combined policy before copying the base.
    let policies = changes
        .checked_add(if changes > 1 { 2 } else { 1 })
        .ok_or_else(|| invalid("items", "too many changes"))?;
    crate::settings::check_entries(
        std::iter::empty(),
        crate::settings::item_count(base),
        policies,
        changes,
    )?;
    let mut base = base.take();
    first["policies"] = Value::Null;
    let mut document = crate::settings::without_added(&first);
    keep_old_rules(&mut base)?;
    if let Some(number) = request.condition
        && keep_condition(&mut document, &first, number).is_none()
    {
        return Err(invalid("condition", "is not a condition of the first run"));
    }
    let conditions = document["conditions"].as_array().map_or(1, Vec::len);
    let variants: sim_core::settings::EventVariants = document
        .get("event_variants")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(decode)?
        .unwrap_or_default();
    let combinations = variants.combinations();
    if let Some(fault) =
        sim_core::settings::too_many_cases(policies, conditions, combinations, "items")
    {
        return Err(error::invalid_settings(vec![fault]));
    }
    document["note"] = json!(request.note);
    // A null is an omitted setting.
    let mut requested = request.items.clone();
    for (index, entry) in requested.iter_mut().enumerate() {
        let Some(fields) = entry.as_object_mut() else {
            continue;
        };
        fields.retain(|_, value| !value.is_null());
        if fields.contains_key("work_center") && fields.contains_key("hours") {
            let field = format!("items[{index}].hours");
            return Err(invalid(&field, "is not a known setting"));
        }
    }
    // One policy with only the entries gives each fault once, with its place in the request.
    let of = |entry: &Value| entry.as_object().and_then(center);
    let rows = requested.iter().enumerate();
    let (centers, items): (Vec<_>, Vec<_>) = rows.partition(|(_, entry)| of(entry).is_some());
    let positions = |rows: &[(usize, _)]| rows.iter().map(|row| row.0).collect::<Vec<_>>();
    let (item_at, center_at) = (positions(&items), positions(&centers));
    let items: Vec<_> = items.into_iter().map(|row| row.1).collect();
    let centers: Vec<_> = centers.into_iter().filter_map(|row| of(row.1)).collect();
    document["policies"] =
        json!([{"name": "test", "item_settings": {"items": items}, "extra_hours": centers}]);
    if let Err(error) = parse_settings(&document) {
        let faults = error.setting_faults().iter().cloned();
        let faults = faults.map(|fault| at_entry(fault, &item_at, &center_at));
        return Err(error::invalid_settings(faults.collect()));
    }
    let entries: Vec<_> = requested.iter().filter_map(Value::as_object).collect();
    // The policy can have such a name itself, if the first run is a test.
    let own = base["name"].as_str().unwrap_or_default();
    let mut names = BTreeSet::from([own.to_owned()]);
    let mut policies = vec![base.clone()];
    for entry in &entries {
        let mut policy = base.clone();
        policy["name"] = json!(unique_name(name(entry), &mut names));
        put(&mut policy, entry);
        policies.push(policy);
    }
    // With one change, the last policy would be equal to the second one.
    if entries.len() > 1 {
        let mut all = base;
        all["name"] = json!(unique_name("All changes".to_owned(), &mut names));
        for entry in &entries {
            put(&mut all, entry);
        }
        policies.push(all);
    }
    document["policies"] = Value::Array(policies);
    Ok(document)
}

async fn first_run(pool: &PgPool, id: Uuid, request: &TestRequest) -> Result<RunRecord, Error> {
    let first = read_record(pool, id).await?;
    if first.status != RunStatus::Completed {
        return Err(error::not_completed(id, first.status));
    }
    // The policy is the first one of the test, and its failure ends a run.
    let failed: Option<i32> = sqlx::query_scalar(
        "SELECT min(condition_number) FROM sim_case
         WHERE sim_run_id = $1 AND policy_number = $2 AND status = 'failed'
             AND ($3::bigint IS NULL OR condition_number = $3)",
    )
    .bind(id)
    .bind(i64::from(request.policy))
    .bind(request.condition.map(i64::from))
    .fetch_one(pool)
    .await?;
    failed.map_or(Ok(first), |number| {
        let message =
            format!("must be one with results, because the policy failed in condition {number}");
        Err(invalid("condition", message))
    })
}

/// Checks a test and returns its cases and the estimated time. It stores nothing.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) for a wrong request,
/// [an unknown run](Error::is_unknown_run) and
/// [a run without results](Error::is_not_completed).
pub async fn check_test(
    pool: &PgPool,
    first: Uuid,
    request: &TestRequest,
) -> Result<CheckAnswer, Error> {
    let run = first_run(pool, first, request).await?;
    check_after(pool, &document(run.settings, request)?, Some(first)).await
}

/// Starts a test. Its settings have the ID of the first run and the changes.
///
/// # Errors
///
/// Returns the errors of [check_test] and of [crate::start_run].
pub async fn start_test(
    pool: &PgPool,
    first: Uuid,
    request: &TestRequest,
) -> Result<StartedRun, Error> {
    let run = first_run(pool, first, request).await?;
    let counted = document(run.settings, request)?;
    let settings = SimulationSettings {
        test: Some(json!({
            "first_run_id": first.to_string(),
            "policy": request.policy,
            "condition": request.condition,
            "items": request.items,
        })),
        ..crate::settings::parse_counted(&counted)?
    };
    crate::launch::start_counted(pool, settings).await
}

/// The change of a value in the trials: a policy of the test minus the policy without a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestChange {
    /// The mean, rounded to six places.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub mean: Option<Decimal>,
    /// The value at 10 percent by nearest rank.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub p10: Option<Decimal>,
    /// The value at 90 percent by nearest rank.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub p90: Option<Decimal>,
}

impl TestChange {
    fn new(pairs: impl IntoIterator<Item = (Decimal, Decimal)>) -> Self {
        let Summary { mean, p10, p90, .. } = differences(pairs).summary;
        let number = |value: Option<Decimal>| value.map(|value| round_stored(value).normalize());
        Self {
            mean: number(mean),
            p10: number(p10),
            p90: number(p90),
        }
    }
}

/// What one policy of a test changed in one condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TestCase {
    /// Number of the condition in the test.
    pub condition_number: u32,
    /// Its name.
    pub condition: String,
    /// Why the case or the policy without a change has no result.
    pub error_message: Option<String>,
    /// Days of all late lines and of all lines not shipped.
    pub late_days: TestChange,
    /// Lines on time.
    pub lines_on_time: TestChange,
    /// Average stock value.
    pub stock_value: TestChange,
    /// Holding cost of this stock in the counted days.
    pub holding_cost: TestChange,
}

/// The results of one policy of a test.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TestPolicy {
    /// Number of the policy in the test.
    pub policy_number: u32,
    /// Its name.
    pub policy: String,
    /// The change of the policy. Null for all changes together.
    pub change: Option<Value>,
    /// The results in each condition.
    pub conditions: Vec<TestCase>,
}

/// The results of a test against its policy without a change.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TestResult {
    /// The run that the test starts from.
    pub first_run_id: String,
    /// Whether this run still exists.
    pub first_run_exists: bool,
    /// Whether the policy without a change has the results of the first run. False means that
    /// somebody changed the data in between. Null if nobody can compare them.
    pub base_matches_first_run: Option<bool>,
    /// Cost of holding stock for one year in percent of its value, as the settings have it.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub holding_cost_pct: Option<Decimal>,
    /// One entry for each change, then all changes together.
    pub policies: Vec<TestPolicy>,
}

fn compare(
    case: &CaseTrials,
    base: Option<&CaseTrials>,
    (percent, days): (Option<Decimal>, u32),
) -> TestCase {
    let failure = |case: &CaseTrials| case.outcome.as_ref().err().cloned();
    let base_trials = base.map(CaseTrials::trials).unwrap_or_default();
    let change = |read: &dyn Fn(&TrialValues) -> Option<Decimal>| {
        let pairs = case.trials().iter().zip(base_trials);
        TestChange::new(pairs.filter_map(|(a, b)| Some((read(a)?, read(b)?))))
    };
    TestCase {
        condition_number: case.case.numbers().1,
        condition: case.condition.clone(),
        error_message: failure(case).or_else(|| base.and_then(failure)),
        late_days: change(&|trial| Some(trial.late_days_total())),
        lines_on_time: change(&|trial| Some(trial.lines_on_time.into())),
        stock_value: change(&|trial| Some(trial.stock_value_avg)),
        holding_cost: change(&|trial| holding_cost(trial.stock_value_avg, percent?, days).ok()),
    }
}

/// Reads the results of a completed test. The holding cost uses the percent of its settings.
///
/// # Errors
///
/// Returns [an unknown run](Error::is_unknown_run), [a run without
/// results](Error::is_not_completed), and [invalid settings](Error::is_invalid_settings) for a
/// run that is no test.
pub async fn read_test(pool: &PgPool, id: Uuid) -> Result<TestResult, Error> {
    let stored = read_run(pool, id).await?;
    let record = &stored.record;
    let test = &record.settings["test"];
    let first = test["first_run_id"]
        .as_str()
        .and_then(|id| Uuid::try_parse(id).ok());
    let Some(first) = first else {
        return Err(invalid("id", "is not a test of changes"));
    };
    let results = stored
        .results
        .as_ref()
        .ok_or_else(|| error::not_completed(id, record.status))?;
    let percent = record.settings["holding_cost_pct"].as_str();
    let holding_cost_pct: Option<Decimal> = percent.and_then(|text| text.parse().ok());
    let days = record.settings["days"].as_u64();
    let days = days.and_then(|days| u32::try_from(days).ok()).unwrap_or(0);
    let mut policies = Vec::<TestPolicy>::new();
    for case in results.iter().filter(|case| case.case.policy > 0) {
        let (policy_number, _) = case.case.numbers();
        if policies
            .last()
            .is_none_or(|last| last.policy_number != policy_number)
        {
            policies.push(TestPolicy {
                policy_number,
                policy: case.policy.clone(),
                change: test["items"].get(case.case.policy - 1).cloned(),
                conditions: Vec::new(),
            });
        }
        // The first policy has all conditions in number order.
        let base = results.get(case.case.condition);
        if let Some(policy) = policies.last_mut() {
            let holding = (holding_cost_pct, days);
            policy.conditions.push(compare(case, base, holding));
        }
    }
    let engine: Option<String> = sqlx::query_scalar(
        "SELECT engine_version FROM sim_run WHERE id = $1 AND status = 'completed'",
    )
    .bind(first)
    .fetch_optional(pool)
    .await?;
    let base_matches_first_run = if engine.as_ref() == Some(&record.engine_version) {
        Some(matches(pool, (first, id), test).await?)
    } else {
        None
    };
    Ok(TestResult {
        first_run_id: first.to_string(),
        first_run_exists: engine.is_some(),
        base_matches_first_run,
        holding_cost_pct,
        policies,
    })
}

/// Compares each trial of the policy without a change with the same trial of the first run.
async fn matches(
    pool: &PgPool,
    (first, test): (Uuid, Uuid),
    request: &Value,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "WITH first AS (
             SELECT CASE WHEN $4::bigint IS NULL THEN condition_number ELSE 1 END AS condition,
                    to_jsonb(r) - '{sim_run_id,policy_number,policy_name,condition_number,condition_name}'::text[]
                        AS trial
             FROM sim_result r WHERE sim_run_id = $1 AND policy_number = $3
              AND ($4 IS NULL OR condition_number = $4)
         ), test AS (
             SELECT condition_number,
                    to_jsonb(r) - '{sim_run_id,policy_number,policy_name,condition_number,condition_name}'::text[]
             FROM sim_result r WHERE sim_run_id = $2 AND policy_number = 1
         )
         SELECT NOT EXISTS (SELECT FROM (TABLE first EXCEPT TABLE test) d)
            AND NOT EXISTS (SELECT FROM (TABLE test EXCEPT TABLE first) d)",
    )
    .bind(first)
    .bind(test)
    .bind(request["policy"].as_i64())
    .bind(request["condition"].as_i64())
    .fetch_one(pool)
    .await
}

#[test]
fn an_item_test_counts_each_requested_change_once() {
    let entries: Vec<_> = (0..10_000)
        .map(|i| json!({"item":i.to_string(),"site":"S","safety_stock_qty":{"set":"1"}}))
        .collect();
    let first = json!({"start_date":"2026-01-05","policies":[{"name":"base","item_settings":{"items":entries}}]});
    let request = |n| TestRequest {
        policy: 1,
        condition: None,
        note: None,
        items: (0..n)
            .map(|i| json!({"item":i.to_string(),"site":"S","safety_stock_qty":{"set":"2"}}))
            .collect(),
    };
    let small = document(first.clone(), &request(10)).unwrap();
    let settings = crate::settings::parse_counted(&small).unwrap();
    assert_eq!(settings.run.policies.len(), 12);
    let error = document(first, &request(100)).unwrap_err();
    assert!(error.setting_faults()[0].message.contains("1020100"));
}
