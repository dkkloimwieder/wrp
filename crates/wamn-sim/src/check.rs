//! The check of settings without a start.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::Days;
use mrp_core::{ExtKey, SourceType};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{Value, json};
use sim_core::input::StartData;
use sim_core::item_settings::ItemChange;
use sim_core::settings::DEFAULT_DAYS;
use sqlx::PgPool;
use uuid::Uuid;

use crate::run::StopOnDrop;
use crate::settings::document as complete_document;
use crate::start::start_data_of_check;
use crate::start_answer::{CheckedForecasts, CheckedOrders, CheckedStock, StartAnswer};
use crate::{
    CompleteSettings, Error, Progress, estimate, launch, message, parse_settings, problems, record,
    store, warm_up,
};

/// What a start with these settings would do.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CheckAnswer {
    /// Whether a start is possible.
    pub can_start: bool,
    /// Every fault of the settings and every problem of the data.
    pub errors: Vec<Value>,
    /// Facts that do not prevent a start.
    pub warnings: Vec<String>,
    /// The counted days of the run. Absent if the settings have a wrong value.
    pub days: Option<u32>,
    /// The warm-up of the run. Absent if a fault leaves it unknown.
    pub warm_up_days: Option<u32>,
    /// The longest chain of lead times in calendar days.
    pub longest_chain_days: Option<u32>,
    /// The longest lead time of one item that the sales need, in calendar days.
    pub longest_lead_time_days: Option<u64>,
    /// The sales orders. Absent if the settings have a fault.
    pub orders: Option<CheckedOrders>,
    /// The forecasts. Absent if the settings have a fault.
    pub forecasts: Option<CheckedForecasts>,
    /// The opening stock. Absent if the settings have a fault.
    pub stock: Option<CheckedStock>,
    /// Number, name, changes and followed defaults of each policy.
    pub policies: Vec<Value>,
    /// Number, name, changes and event variants of each condition.
    pub conditions: Vec<Value>,
    /// Entries of `vary` that are equal to an earlier one.
    pub left_out: u32,
    /// The first check of each case. Absent if the data was not read.
    pub cases: Option<Vec<CheckedCase>>,
    /// Trials of all cases. Absent if the settings have a fault.
    pub trials: Option<u32>,
    /// Schedules of all cases and trials until the last counted day, with and without an MRP
    /// run. Absent if the settings have a fault.
    pub replans: Option<u32>,
    /// MRP runs of all cases and trials until the last counted day. Absent if the settings
    /// have a fault.
    pub mrp_runs: Option<u32>,
    /// The expected time. Absent without an earlier run.
    pub estimate: Option<Estimate>,
}

/// The first check of one policy in one condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedCase {
    /// The number of the policy, from 1.
    pub policy_number: u32,
    /// The number of the condition, from 1.
    pub condition_number: u32,
    /// Why the changed data of this case is not valid.
    pub error_message: Option<String>,
    /// What the item settings change.
    pub item_changes: Vec<ItemChange>,
}

/// The expected time of a calculation without the read of the data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Estimate {
    /// The seconds of the calculation until the last counted day. Extra days can add time.
    pub seconds: u64,
    /// The seconds for each MRP run with its schedule in the measured run. A schedule alone
    /// counts as 0.4 of it.
    #[serde(with = "rust_decimal::serde::str")]
    pub seconds_per_replan: Decimal,
    /// The ID of the run that was measured.
    pub from_run: String,
    /// The threads of the measured run.
    pub from_run_threads: u32,
    /// The threads of the new run.
    pub threads: u32,
}

impl CheckAnswer {
    /// Returns the answer for settings that nobody read yet.
    fn new(document: &Value) -> Self {
        let number = |name: &str| document[name].as_u64().and_then(|n| u32::try_from(n).ok());
        let days = &document["days"];
        Self {
            can_start: false,
            errors: Vec::new(),
            warnings: Vec::new(),
            days: if days.is_null() {
                Some(DEFAULT_DAYS)
            } else {
                number("days")
            },
            warm_up_days: number("warm_up_days"),
            longest_chain_days: None,
            longest_lead_time_days: None,
            orders: None,
            forecasts: None,
            stock: None,
            policies: Vec::new(),
            conditions: Vec::new(),
            left_out: 0,
            cases: None,
            trials: None,
            replans: None,
            mrp_runs: None,
            estimate: None,
        }
    }

    /// Adds the size of the run. The entries are those that a start stores.
    fn describe(&mut self, settings: &CompleteSettings) -> Result<(), Error> {
        let run = &settings.run;
        let stored = complete_document(settings)?;
        let names = store::policy_names(&stored).into_iter();
        let policies = names.zip(store::policy_changes(&stored));
        let policies = policies.zip(record::from_default(&stored)).zip(1_u32..);
        self.policies = policies
            .map(|(((name, changes), from_default), number)| {
                let index = usize::try_from(number - 1).unwrap_or(usize::MAX);
                let mut own = stored["policies"][index].clone();
                if let Some(fields) = own.as_object_mut() {
                    fields.remove("name");
                }
                json!({
                    "number": number, "name": name, "settings": own, "changes": changes,
                    "from_default": from_default
                })
            })
            .collect();
        let conditions = record::conditions(&stored);
        let changes = record::condition_changes(&conditions);
        let conditions = conditions.into_iter().zip(changes).zip(1..);
        self.conditions = conditions
            .map(|((condition, changes), number)| {
                json!({
                    "number": number, "name": condition.name, "changes": changes,
                    "event_variants": condition.event_variants
                })
            })
            .collect();
        let left_out = stored["generated_from"]["left_out"].as_u64();
        self.left_out = left_out.and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
        self.days = Some(run.days);
        let cases = u32::try_from(run.cases()).ok();
        self.trials = cases.and_then(|cases| cases.checked_mul(run.trials));
        Ok(())
    }

    /// Adds the errors that the user can correct. Every other error goes on.
    fn refuse(&mut self, error: Error) -> Result<(), Error> {
        if error.is_invalid_settings() {
            self.errors = error.setting_faults().iter().map(|f| json!(f)).collect();
        } else if error.is_unsupported_data() {
            self.errors = error.data_problems().iter().map(|p| json!(p)).collect();
        } else {
            return Err(error);
        }
        Ok(())
    }
}

/// Checks settings against the data and stores nothing.
///
/// This works also during a run, because it needs no lock. It makes the same entries
/// and has the same checks as a start, and it also reads the complete data. A fault of
/// the settings or of the data is a part of the answer. Nobody can find an error here
/// that only a later plan has.
///
/// The work stops before its next step when the future is dropped.
///
/// # Errors
///
/// Returns an error for a database failure.
pub async fn check_settings(pool: &PgPool, document: &Value) -> Result<CheckAnswer, Error> {
    check_after(pool, document, None).await
}

/// Does the work of [check_settings]. The expected time comes from the first run, if given.
pub(crate) async fn check_after(
    pool: &PgPool,
    document: &Value,
    first: Option<Uuid>,
) -> Result<CheckAnswer, Error> {
    let mut answer = CheckAnswer::new(document);
    let prepare = async {
        let settings = if first.is_some() {
            crate::settings::parse_counted(document)?
        } else {
            parse_settings(document)?
        };
        let (read, prepared) = launch::prepare(pool, settings).await?;
        Ok::<_, Error>((read.tx, prepared))
    };
    let (mut tx, mut prepared) = match prepare.await {
        Ok(prepared) => prepared,
        Err(error) => {
            answer.refuse(error)?;
            return Ok(answer);
        }
    };
    let run = &prepared.settings.run;
    let problems = problems::counted(&mut tx, run, &prepared.settings.timezone).await?;
    answer.errors = problems.iter().map(|problem| json!(problem)).collect();
    if let Err(error) = prepared.fill_warm_up(&mut tx).await {
        answer.refuse(error)?;
        return Ok(answer);
    }
    tx.commit().await?;
    let settings = prepared.settings;
    // Not before the warm-up, because an answer with a wrong setting has no entries.
    answer.describe(&settings)?;
    let schedules = settings.run.counted_replans();
    let mrp_runs = settings.run.counted_mrp_runs();
    answer.warm_up_days = Some(settings.run.warm_up_days);
    answer.replans = schedules.and_then(|count| u32::try_from(count).ok());
    answer.mrp_runs = mrp_runs.and_then(|count| u32::try_from(count).ok());
    answer.warnings = prepared.warnings;

    let progress = Arc::new(Progress::default());
    let _stop = StopOnDrop(Arc::clone(&progress));
    let mut start = StartAnswer::new(&settings);
    if answer.errors.is_empty() {
        match start_data_of_check(pool, &settings, &progress).await {
            Ok(read) => {
                let measure = move |_: &Progress| {
                    start.measure(&read);
                    let lead = read.measured.as_ref().and_then(|need| {
                        let (base, settings) = (&read.data.bases[0], &read.data.settings);
                        warm_up::longest_lead(base, settings, &need.factory, &need.profile)
                            .ok()
                            .flatten()
                    });
                    (read, start, lead)
                };
                let (read, measured, lead) = progress.blocking(measure).await?;
                start = measured;
                answer.longest_lead_time_days = lead;
                let data = &read.data;
                answer.longest_chain_days = Some(read.chain);
                answer.warnings.extend_from_slice(&data.warnings);
                // A late first sale of generated orders is a choice of the user.
                if read.orders.is_none() {
                    answer.warnings.extend(late_sales(data));
                }
                answer.cases = Some(cases(pool, data).await?);
            }
            Err(error) if error.is_unsupported_data() || error.is_invalid_settings() => {
                answer.refuse(error)?;
            }
            Err(error) if error.is_database_failure() => return Err(error),
            Err(error) => {
                let text = readable(pool, &error.to_string()).await?;
                answer.errors = vec![json!({"code": "start_data", "count": 1, "message": text})];
            }
        }
    }
    answer.orders = Some(start.orders);
    answer.forecasts = Some(start.forecasts);
    answer.stock = Some(start.stock);
    let units = schedules.zip(mrp_runs);
    let units = units.map(|(schedules, mrp_runs)| estimate::units(schedules, mrp_runs));
    if let (Some(speed), Some(units)) = (estimate::speed(pool, first).await?, units) {
        let threads = settings.run.threads.unwrap_or(1);
        answer.estimate = speed.seconds(units).map(|seconds| Estimate {
            seconds,
            seconds_per_replan: speed.seconds_per_replan.normalize(),
            from_run: speed.run_id.to_string(),
            from_run_threads: speed.threads,
            threads,
        });
        if speed.threads != threads {
            answer.warnings.push(format!(
                "The expected time comes from a run with another number of threads. That run had {}, and this one has {threads}.",
                speed.threads
            ));
        }
    }
    let first = answer.cases.iter().flatten();
    let mut first = first.filter(|case| case.policy_number == 1);
    // A failure of the base policy ends the run.
    answer.can_start = answer.errors.is_empty() && first.all(|case| case.error_message.is_none());
    Ok(answer)
}

async fn cases(pool: &PgPool, data: &StartData) -> Result<Vec<CheckedCase>, Error> {
    let number = |index: usize| u32::try_from(index).unwrap_or(u32::MAX - 1) + 1;
    let mut cases = Vec::with_capacity(data.cases.len());
    for start in &data.cases {
        let error_message = match &start.fault {
            Some(fault) => Some(readable(pool, fault).await?),
            None => None,
        };
        cases.push(CheckedCase {
            policy_number: number(start.case.policy),
            condition_number: number(start.case.condition),
            error_message,
            item_changes: start.item_changes.clone(),
        });
    }
    Ok(cases)
}

/// Returns the first line of a failure with business numbers in place of the keys.
async fn readable(pool: &PgPool, text: &str) -> Result<String, Error> {
    let text = message::readable(&mut *pool.acquire().await?, text).await;
    Ok(text.lines().next().unwrap_or_default().to_owned())
}

/// Returns the warnings about the release of work orders, for the check and for the run.
pub(crate) fn release_warnings(data: &StartData) -> Vec<String> {
    let policies = &data.settings.policies;
    let mut warnings = Vec::new();
    for policy in policies {
        if policy.effective_release_days() > 0 && policy.max_days_early != 0 {
            warnings.push(format!(
                "Policy {} releases work ahead. Released jobs start as early as possible, so Early start has no effect.",
                policy.name
            ));
        }
    }
    let fences = time_fences(data);
    if fences.is_empty() {
        return warnings;
    }
    // The release concerns only work orders, so only made items count.
    let items = |count: usize| match count {
        1 => ("1 item has a planning time fence.".to_owned(), "Its"),
        count => (
            format!("{count} items have a planning time fence."),
            "Their",
        ),
    };
    // Each plan moves the orders to the end of the fence. A job then starts only if this day,
    // less its early start, comes before the next plan.
    let never = fences.values().filter(|fence| {
        policies.iter().any(|policy| {
            let early = u32::try_from(policy.max_days_early);
            policy.effective_release_days() == 0
                && early.is_ok_and(|early| {
                    u64::from(policy.replan_days) + u64::from(early) <= u64::from(**fence)
                })
        })
    });
    let never = never.count();
    if never > 0 {
        let (items, their) = items(never);
        let their = their.to_lowercase();
        warnings.push(format!(
            "{items} With Release window 0, {their} orders inside the fence move with each plan and never start."
        ));
    }
    let mut longer = BTreeSet::new();
    let mut most = 0;
    for policy in policies {
        let release = u64::from(policy.effective_release_days());
        for (item, fence) in &fences {
            let window = u64::from(policy.replan_days) + u64::from(*fence);
            if release > 0 && window > release {
                longer.insert(*item);
                most = most.max(window);
            }
        }
    }
    if !longer.is_empty() {
        let (items, their) = items(longer.len());
        warnings.push(format!(
            "{items} {their} orders are released up to {most} days ahead."
        ));
    }
    warnings
}

/// Returns the longest planning time fence of each made item that has one.
fn time_fences(data: &StartData) -> BTreeMap<&ExtKey, u32> {
    let mut fences = BTreeMap::new();
    for base in &data.bases {
        let sources = base.snapshot.sources.iter();
        let made: BTreeSet<_> = sources
            .filter(|source| source.active && source.source_type == SourceType::Make)
            .map(|source| (&source.item_id, &source.site_location_id))
            .collect();
        for policy in &base.snapshot.policies {
            let days = policy.planning_time_fence_days;
            if days > 0 && made.contains(&(&policy.item_id, &policy.site_location_id)) {
                let longest = fences.entry(&policy.item_id).or_insert(0);
                *longest = days.max(*longest);
            }
        }
    }
    fences
}

/// Returns a warning if the first third of the simulated days has no sale.
fn late_sales(data: &StartData) -> Option<String> {
    let settings = &data.settings;
    let days = settings.simulated_days() / 3;
    let end = settings.start_date.checked_add_days(Days::new(days))?;
    let mut sales = data.bases.first()?.opening.sales.iter();
    let time = match days {
        1 => "on the first simulated day".to_owned(),
        days => format!("in the first {days} simulated days"),
    };
    (days > 0 && !sales.any(|sale| sale.need_date < end))
        .then(|| format!("No sale is due {time}, so the factory has little work then."))
}
