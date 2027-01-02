//! Start data of a simulation from one read-only transaction.
//!
//! Policies with the same planning settings share one long extraction. It
//! covers every planning day of the run. Everything that the simulation does
//! not support is found here, before the first trial.
//!
//! Data that is wrong only in the extra days does not prevent a run. The run then has
//! fewer extra days and a warning.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::sync::Arc;

use chrono::{DateTime, Days, NaiveDate, Utc};
use cost_core::{CostErrors, CostFaultCode, CostInput, StandardCosts, standard_costs};
use mrp_core::{
    DemandRef, ExtKey, NodeKey, OpeningStock, PlanError, PlanningSnapshot, PoolNodeKey, SourceType,
    SupplyType, catalog_faults, graph, horizon,
};
use rust_decimal::Decimal;
use sched_core::{ResourceSelector, SchedTime, StaticSchedule};
use serde_json::Value;
use sim_core::SimError;
use sim_core::assign::{RouteLine, Routes};
use sim_core::basis::{CostBasis, Period, StationCalendar};
use sim_core::calendar::{ClockDay, SimClock};
use sim_core::charts::SalesLineOwner;
use sim_core::demand::{AverageDemand, average_demand};
use sim_core::engine::Names;
use sim_core::extra_hours::{CenterFacts, CenterName, ShiftCalendars};
use sim_core::input::{
    Case, CaseStart, ConditionStart, FactoryData, PlanningInputs, SalesDetails, StartData,
    changed_inputs, changes_inputs,
};
use sim_core::item_settings::{self, ItemChange, ItemContext};
use sim_core::open_orders::OpenOrderFault;
use sim_core::settings::{CombineDays, Condition, Policy, RunSettings};
use sim_core::vendors::VendorData;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;
use wamn_mrp::extract::{cost_input, cost_snapshot};
use wamn_mrp::{ExtractOptions, Extracted, Rows};
use wamn_sched::{static_on, stored_shifts};

use crate::check::release_warnings;
use crate::generate::factory::Factory;
use crate::generate::profile::DemandProfile;
use crate::generate::stock;
use crate::given::GivenOrders;
use crate::open_orders::OpenWork;
use crate::start_read::{self, KnownStart, StartRead};
use crate::warm_up::StockDays;
use crate::{
    CompleteSettings, DataProblem, DataProblemCode, Error, Progress, error, fingerprint, given,
    message, open_orders, problems, processors, vendors, warm_up,
};

/// Days after the last extra day in which every site must have a working day.
const CLOSED_DAYS: u32 = 366;
/// Longest time after the last extra day that the calendars cover.
const MAX_MARGIN_DAYS: u32 = 3_660;
/// Active stations of each work center. As in the scheduler, a group replaces
/// the own resource of a work center.
const STATIONS: &str =
    "SELECT DISTINCT w.id AS work_center_id, r.id AS resource_id FROM work_center w
     LEFT JOIN sched_resource_group g ON g.work_center_id = w.id
     LEFT JOIN sched_resource_group_member m ON m.group_id = g.id
     JOIN sched_resource r ON r.active
      AND (r.id = m.resource_id OR (g.id IS NULL AND r.work_center_id = w.id))";

/// Reads and checks everything that a simulation needs.
///
/// Opens one read-only transaction, so all policies see the same data. Reads
/// again with a longer range until it covers the calculation horizon of the
/// last plan.
///
/// The settings of the answer have fewer extra days if the data does not allow a plan on
/// each of them. A warning then gives the reason.
///
/// # Errors
///
/// Returns [unsupported data](Error::is_unsupported_data) with
/// [every problem](Error::data_problems) for orders and stock that the
/// simulation does not support, for missing costs, for missing sources and for
/// work centers without an open station.
/// Other invalid catalog data gives the error of MRP or of the scheduler.
/// Also fails if the planning time zone is not the one of the settings.
pub async fn start_data(pool: &PgPool, settings: &CompleteSettings) -> Result<StartData, Error> {
    // Not every caller gets its settings from complete_settings.
    settings.run.validate(processors())?;
    let read = read_in_transaction(pool, settings, &Arc::default(), false).await?;
    Ok(read.data)
}

/// The start data with facts about its orders and its stock.
pub(crate) struct ReadStart {
    rates: BTreeMap<ExtKey, cost_core::Rate>,
    pub(crate) data: StartData,
    /// The longest chain of lead times in calendar days.
    pub(crate) chain: u32,
    /// The orders that are in no table.
    pub(crate) orders: Option<GivenOrders>,
    /// The need of the sales. Absent if nothing uses it.
    pub(crate) measured: Option<Measured>,
}

/// The factory and the average need of its items.
#[derive(Clone)]
pub(crate) struct Measured {
    pub(crate) factory: Arc<Factory>,
    pub(crate) profile: Arc<DemandProfile>,
}

/// Does the work of [start_data] without the checksums of the data.
///
/// The answer always has the need of the sales.
pub(crate) async fn start_data_of_check(
    pool: &PgPool,
    settings: &CompleteSettings,
    progress: &Arc<Progress>,
) -> Result<ReadStart, Error> {
    read_in_transaction(pool, settings, progress, true).await
}

async fn begin(pool: &PgPool, settings: &CompleteSettings) -> Result<StartRead, Error> {
    // Complete settings have every choice, so nothing changes in them.
    start_read::begin(pool, &mut settings.run.clone()).await
}

async fn read_in_transaction(
    pool: &PgPool,
    settings: &CompleteSettings,
    progress: &Arc<Progress>,
    measure: bool,
) -> Result<ReadStart, Error> {
    let mut start = begin(pool, settings).await?;
    let known = start.known();
    let read = read_shorter(&mut start.tx, settings, &known, progress, measure).await?;
    let tx = start.tx;
    tx.commit().await?;
    Ok(read)
}

/// Does the work of [start_data] with the threads of a run that somebody can cancel.
///
/// The second value has the checksums of the data.
pub(crate) async fn start_data_of_run(
    pool: &PgPool,
    settings: &CompleteSettings,
    progress: &Arc<Progress>,
) -> Result<(StartData, Value, crate::facts::Facts), Error> {
    let mut start = begin(pool, settings).await?;
    let known = start.known();
    let read = read_shorter(&mut start.tx, settings, &known, progress, false).await?;
    let mut tx = start.tx;
    let ReadStart {
        data,
        orders,
        rates,
        ..
    } = read;
    let checksums = fingerprint::fingerprint(&mut tx, &data, orders.as_ref()).await?;
    let facts = crate::facts::read(&mut tx, &data, &rates).await?;
    tx.commit().await?;
    // The total of the run has the plans of all extra days.
    let impossible = settings.run.policies.iter().map(|policy| {
        let possible = data.settings.plans(policy);
        settings.run.plans(policy).saturating_sub(possible)
    });
    progress.set_extent(&data.settings, impossible.collect());
    Ok((data, checksums, facts))
}

/// Reads the data, and reads it again without the extra days if they are the reason of an error.
async fn read_shorter(
    db: &mut PgConnection,
    settings: &CompleteSettings,
    known: &KnownStart,
    progress: &Arc<Progress>,
    measure: bool,
) -> Result<ReadStart, Error> {
    // The state of the read is large, so it lies on the heap and not in every caller.
    match Box::pin(read(db, settings, known, progress, measure)).await {
        // Another read takes long with many items, so this is only for the errors that need it.
        Err(error) if settings.run.max_extra_days > 0 && error.can_need_a_shorter_range() => {
            let mut settings = settings.clone();
            settings.run.max_extra_days = 0;
            let mut read = Box::pin(read(db, &settings, known, progress, measure)).await?;
            let warning = fewer_days(0, &error.to_string());
            read.data.warnings.insert(0, warning);
            Ok(read)
        }
        read => read,
    }
}

/// Tells why a run has fewer extra days than its settings.
fn fewer_days(days: u32, reason: &str) -> String {
    let days = match days {
        0 => "no extra days".to_owned(),
        1 => "at most 1 extra day".to_owned(),
        _ => format!("at most {days} extra days"),
    };
    // A backtrace can follow in the next lines.
    let reason = reason.lines().next().unwrap_or_default();
    format!("The run has {days} after the counted days. {reason}")
}

/// Planning settings that change the extraction.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PlanningSettings {
    display_horizon_days: u32,
    combine_days: Option<CombineDays>,
    plan_capacity: Option<bool>,
    capacity_limit_pct: Option<Decimal>,
    capacity_buffer_days: Option<u32>,
    forecast_scenario: String,
}

impl PlanningSettings {
    fn new(policy: &Policy) -> Self {
        Self {
            display_horizon_days: policy.display_horizon_days,
            combine_days: policy.combine_days,
            plan_capacity: policy.plan_capacity,
            capacity_limit_pct: policy.capacity_limit_pct,
            capacity_buffer_days: policy.capacity_buffer_days,
            forecast_scenario: policy.forecast_scenario.clone(),
        }
    }

    fn options(&self, snapshot_at: DateTime<Utc>, rows: Rows) -> ExtractOptions {
        ExtractOptions {
            rows,
            plan_capacity: self.plan_capacity,
            combine_days: self.combine_days.map(|combine| match combine {
                CombineDays::Item => wamn_mrp::CombineDays::Item,
                CombineDays::Days(days) => wamn_mrp::CombineDays::Days(days),
            }),
            display_horizon_days: self.display_horizon_days,
            forecast_scenario: self.forecast_scenario.clone(),
            capacity_limit_pct: self.capacity_limit_pct,
            capacity_buffer_days: self.capacity_buffer_days,
            ..ExtractOptions::new(snapshot_at)
        }
    }
}

/// One extraction for all planning days of its policies.
struct Group {
    settings: PlanningSettings,
    keep_operations: bool,
    days: BTreeSet<NaiveDate>,
    /// First date after the counted days.
    end_date: NaiveDate,
}

/// A long snapshot with the calculation horizon of each planning day.
struct Long {
    hours: wamn_mrp::extract::OpeningHours,
    snapshot: PlanningSnapshot,
    horizons: Arc<BTreeMap<NaiveDate, NaiveDate>>,
    /// Each planning day with the end of its display horizon.
    days: Arc<Vec<(NaiveDate, NaiveDate)>>,
    warnings: Vec<String>,
    /// Items without a valid source, with the date of the first such plan and
    /// a text about the nearest sources.
    uncovered: BTreeMap<NodeKey, (NaiveDate, String)>,
    /// First plan that MRP refuses for another reason. A data problem can explain it better.
    refused: Option<(NaiveDate, PlanError)>,
}

/// Rows that a run uses in place of those of the database.
struct Given {
    sales_date: String,
    rows: Rows,
    /// The generated stock. It needs the first extraction.
    stock: Vec<OpeningStock>,
}

fn published_slot(
    slot: wamn_mrp::extract::PublishedOperation,
    start_at: DateTime<Utc>,
) -> sim_core::open_orders::PublishedSlot {
    sim_core::open_orders::PublishedSlot {
        start_date: slot.start_date,
        start: SchedTime((slot.start.max(start_at) - start_at).num_seconds()),
        end: SchedTime((slot.end.max(start_at) - start_at).num_seconds()),
        days: slot.days,
    }
}

#[test]
fn a_slot_crossing_midnight_keeps_its_finish() {
    let start = DateTime::UNIX_EPOCH;
    let slot = published_slot(
        wamn_mrp::extract::PublishedOperation {
            start_date: (start - chrono::TimeDelta::days(1)).date_naive(),
            start: start - chrono::TimeDelta::hours(2),
            end: start + chrono::TimeDelta::hours(1),
            days: Default::default(),
        },
        start,
    );
    assert_eq!((slot.start, slot.end), (SchedTime(0), SchedTime(3600)));
}

#[test]
fn published_work_before_the_trial_has_a_valid_finish() {
    let start = DateTime::UNIX_EPOCH;
    let slot = published_slot(
        wamn_mrp::extract::PublishedOperation {
            start_date: (start - chrono::TimeDelta::days(1)).date_naive(),
            start: start - chrono::TimeDelta::hours(18),
            end: start - chrono::TimeDelta::hours(14),
            days: std::collections::BTreeMap::from([(start.date_naive(), 14400)]),
        },
        start,
    );
    assert_eq!(slot.start_date.succ_opt(), Some(start.date_naive()));
    assert_eq!(slot.end, SchedTime(0));
    assert_eq!(slot.days[&start.date_naive()], 14400);
}

async fn read(
    db: &mut PgConnection,
    complete: &CompleteSettings,
    known: &KnownStart,
    progress: &Arc<Progress>,
    measure: bool,
) -> Result<ReadStart, Error> {
    let mut settings = complete.run.clone();
    settings.validate(processors())?;
    let timezone: String =
        sqlx::query_scalar("SELECT timezone FROM system_setting WHERE singleton_key")
            .fetch_one(&mut *db)
            .await?;
    if timezone != complete.timezone {
        return Err(error::timezone_changed(&complete.timezone, &timezone));
    }
    let start_at = midnight(db, &timezone, settings.start_date).await?;
    let counted = problems::counted(db, &settings, &timezone).await?;
    let orders = given::orders(db, &settings, &timezone, None).await?;
    let details = match &orders {
        Some(_) => SalesDetails::default(),
        None => sales_details(db).await?,
    };
    let sales = orders.as_ref().map(|orders| Arc::clone(&orders.sales));
    let mut given = Given {
        sales_date: complete.sales_date.clone(),
        rows: given::rows(&settings, sales),
        stock: Vec::new(),
    };

    let mut positions = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut group_of = Vec::with_capacity(settings.policies.len());
    for policy in &settings.policies {
        let planning = PlanningSettings::new(policy);
        let index = *positions.entry(planning.clone()).or_insert(groups.len());
        if index == groups.len() {
            groups.push(Group {
                settings: planning,
                keep_operations: false,
                days: BTreeSet::new(),
                end_date: settings.end_date().unwrap_or(settings.start_date),
            });
        }
        let items = &policy.item_settings;
        groups[index].keep_operations |= items.operation_yield_pct.is_some()
            || items
                .items
                .iter()
                .any(|entry| entry.operation_yield_pct.is_some());
        groups[index].days.extend(settings.replan_dates(policy));
        group_of.push(index);
    }
    let mut longs = Vec::with_capacity(groups.len());
    for group in &groups {
        match read_long(db, group, &given, start_at, None, progress).await {
            Ok(long) => longs.push(long),
            // An open order can be the reason of this error, so name all of them.
            Err(_) if !counted.is_empty() => return Err(error::unsupported_data(counted)),
            Err(error) => return Err(error),
        }
    }
    assert!(!longs.is_empty(), "valid settings have a policy");
    let late = shorten_extra_days(&mut longs, &mut settings);
    let data = Box::pin(read_costs(
        db,
        &settings,
        &timezone,
        &mut longs,
        None,
        counted.clone(),
        progress,
    ))
    .await?;
    let mut facts = known.facts.clone();
    facts.extend(problems::freed(db, &settings, &timezone).await?);
    let mut work = match &orders {
        Some(_) => OpenWork::default(),
        None => {
            open_orders::read(
                db,
                &timezone,
                settings.start_date,
                start_at,
                &known.from_bom,
            )
            .await?
        }
    };
    // All groups see the same orders, but only a capacity plan reads stored days.
    let group = longs
        .iter()
        .position(|long| long.snapshot.capacity.is_some())
        .unwrap_or(0);
    let hours = std::mem::take(&mut longs[group].hours);
    for (job, stored) in hours.stored {
        work.progress.entry(job).or_default().stored = stored;
    }
    for (job, operations) in hours.published {
        let progress = work.progress.entry(job).or_default();
        for (line, slot) in operations {
            progress
                .scheduled
                .insert(line, published_slot(slot, start_at));
        }
    }
    facts.extend(late_purchases(db, &longs[0].snapshot).await?);
    let needs_stock = settings.generated_stock.is_some();
    let measured = if measure || needs_stock {
        let snapshot = &longs[0].snapshot;
        match measured(db, &settings, &timezone, orders.as_ref(), snapshot).await {
            Ok(measured) => Some(measured),
            // Only the numbers of the check need it here, so the run can go on without it.
            Err(error) if !needs_stock && !error.is_database_failure() => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let mut covers = Vec::new();
    if let Some((numbers, measured)) = settings.generated_stock.as_ref().zip(measured.clone()) {
        let numbers = given::stock_settings(numbers);
        let (made, read) = progress
            .blocking(move |_| {
                let Measured { factory, profile } = &measured;
                let made = stock::generate(factory, &longs[0].snapshot, profile, &numbers);
                (made, longs)
            })
            .await?;
        let made = made.map_err(given::stock_fault)?;
        longs = read;
        facts.extend(given::without_stock(&made));
        covers = made.rows.iter().filter_map(|row| row.cover_days).collect();
        given.stock = given::opening_stock(made, &longs[0].snapshot.common_pool_id);
        for long in &mut longs {
            long.snapshot.opening_stock.clone_from(&given.stock);
        }
    }
    let read = Read {
        longs,
        data,
        through: None,
    };
    let request = Request {
        given: &given,
        settings: &settings,
        timezone: &timezone,
        start_at,
        counted: &counted,
        details: &details,
        groups: &groups,
        group_of: &group_of,
    };
    let (read, changes, shortened) =
        Box::pin(change_and_read_farther(db, &request, read, progress)).await?;
    let Read { longs, data, .. } = read;
    let Costs {
        costed,
        costs,
        standard,
        revisions,
        last: counted_through,
        vendors,
    } = data;
    facts.extend(vendors::warning(&settings, &vendors));
    if let Some(error) = late.and_then(|late| late.error(&costs.names)) {
        facts.push(fewer_days(settings.max_extra_days, &error.to_string()));
    }
    facts.extend(shortened);
    facts.extend(no_later_need(&longs, &settings));

    let last = longs.iter().map(|long| long.snapshot.calc_horizon_date);
    // The last schedule can be much later than the last plan, and it covers as many days.
    let schedules = settings.policies.iter().filter_map(|policy| {
        let day = settings.schedule_dates(policy).last()?;
        day.checked_add_days(Days::new(policy.display_horizon_days.into()))
    });
    let last = last.chain(schedules).max().unwrap_or(settings.start_date);
    let end = settings.last_date().unwrap_or(settings.start_date);
    let margin = margin_days(&longs[0].snapshot, &settings.conditions);
    let end = end.checked_add_days(Days::new(margin.into()));
    let end = end.map_or(last, |end| end.max(last)).succ_opt();
    let end = end.ok_or_else(|| error::out_of_range("the last date of the simulation"))?;
    let end_at = midnight(db, &timezone, end).await?;
    let mut schedule = static_on(db, start_at, end_at, &revisions).await?;
    // A skipped start date shares time zero with the following date. The
    // scheduler starts at the visible date, but simulation arrays need both.
    let tomorrow = settings
        .start_date
        .succ_opt()
        .ok_or_else(|| error::out_of_range("the second date of the simulation"))?;
    if midnight(db, &timezone, tomorrow).await? == start_at {
        schedule.local_days.insert(
            0,
            sched_core::LocalDay {
                start_at: SchedTime(0),
                end_at: SchedTime(0),
                clock_change_at: Some(SchedTime(0)),
            },
        );
        for cutoffs in schedule.receiving_cutoffs.values_mut() {
            cutoffs.insert(0, SchedTime(0));
        }
    }
    if let Some(problem) = closed_stations(db, &schedule).await? {
        return Err(error::unsupported_data(vec![problem]));
    }
    let clock = clock(settings.start_date, &schedule)?;
    let stations = stations(db, &schedule).await?;
    let owners = match &orders {
        Some(orders) => orders.owners.clone(),
        None => owners(db, &longs, &details).await?,
    };
    let centers = if settings
        .policies
        .iter()
        .any(|policy| !policy.extra_hours.is_empty())
    {
        let shifts = ShiftCalendars {
            by_calendar: stored_shifts(db, start_at, end_at, &timezone).await?,
            end_at: SchedTime(end_at.signed_duration_since(start_at).num_seconds()),
        };
        Some((center_facts(db).await?, shifts))
    } else {
        None
    };
    let pools = pools(db).await?;
    let lines = route_lines(db, &longs, &schedule).await?;
    let sold = match &orders {
        Some(orders) => {
            facts.extend(orders.warnings.iter().cloned());
            orders.sold.clone()
        }
        None => warm_up::sold(db).await?,
    };
    let need = settings.generated_stock.is_some().then(|| measured.clone());

    type Complete = Result<(StartData, u32, Vec<ExtKey>), Vec<OpenOrderFault>>;
    let complete = move |_: &Progress| -> Result<Complete, Error> {
        let ids: Vec<_> = schedule
            .resources
            .iter()
            .map(|row| row.id.clone())
            .collect();
        let mut warnings = BTreeSet::new();
        let mut processing_days = BTreeMap::new();
        let mut bases = Vec::with_capacity(longs.len());
        let mut horizons = Vec::with_capacity(longs.len());
        for long in longs {
            for policy in long
                .snapshot
                .policies
                .iter()
                .filter(|p| p.gr_processing_days > 0)
            {
                let node = NodeKey {
                    item_id: policy.item_id.clone(),
                    site_location_id: policy.site_location_id.clone(),
                };
                processing_days.insert(node, policy.gr_processing_days);
            }
            warnings.extend(long.warnings);
            horizons.push(long.horizons);
            let mut base = PlanningInputs::new(long.snapshot, &details, ids.clone())?;
            base.later_horizons = settings.max_extra_days > 0;
            bases.push(base);
        }
        let period = Period::new(&clock, &settings)?;
        let basis = CostBasis::new(&costed, &costs.unit_costs, &standard, &stations, period)?;
        let numbers = |names: BTreeMap<ExtKey, cost_core::Name>| {
            let rows = names.into_iter();
            rows.map(|(id, name)| (id, name.number)).collect()
        };
        let routes = Routes {
            operations: schedule
                .operations
                .iter()
                .map(|(id, route)| (ExtKey(id.0.clone()), route.len()))
                .collect(),
            lines,
        };
        let made_items = item_settings::made_items(&costed, &standard)?;
        let factory = Arc::new(FactoryData {
            component_yields: costed
                .boms
                .iter()
                .flat_map(|b| &b.components)
                .map(|l| (l.bom_operation_line_id.clone(), l.component_yield_pct))
                .collect(),
            operation_yields: costed
                .sources
                .iter()
                .map(|s| (s.id.clone(), s.operation_yields.clone()))
                .collect(),
            clock,
            schedule,
            routes,
            processing_days,
            names: Names {
                items: numbers(costs.names.items),
                sites: numbers(costs.names.sites),
            },
            pools,
            // Every extraction has the same items.
            whole_items: bases[0]
                .snapshot
                .whole_items()
                .into_iter()
                .cloned()
                .collect(),
            made_items,
        });
        let mut complete = Vec::new();
        for base in &mut bases {
            // Every extraction has the same orders.
            let left = base.load_open_orders(&factory, &basis, &work.progress)?;
            if !left.faults.is_empty() {
                return Ok(Err(left.faults));
            }
            complete = left.complete;
        }
        facts.extend(work.warning(&complete));
        let bases: Vec<_> = bases.into_iter().map(Arc::new).collect();
        let mut conditions = Vec::with_capacity(settings.conditions.len());
        for (condition, demand) in settings.conditions.iter().zip(changes.demands) {
            conditions.push(ConditionStart {
                factory: sim_core::conditions::factory(&factory, condition)?,
                demand,
            });
        }
        let mut cases = Vec::with_capacity(settings.cases());
        let mut changed = changes.cases.into_iter();
        for (policy, base) in group_of.iter().enumerate() {
            for condition in 0..settings.conditions.len() {
                let changed = changed.next().flatten().unwrap_or_else(|| Changed {
                    horizons: horizons[*base].clone(),
                    item_changes: Vec::new(),
                    fault: None,
                });
                cases.push(CaseStart {
                    case: Case { policy, condition },
                    base: *base,
                    horizons: changed.horizons,
                    item_changes: changed.item_changes,
                    fault: changed.fault,
                    longer: None,
                });
            }
        }
        let context = &changes.context;
        let items = item_settings::warnings(&settings, &cases, &bases, &conditions, context);
        warnings.extend(items);
        let outside = sim_core::conditions::warnings(&settings, &cases, &bases, context, &factory);
        warnings.extend(outside);
        // Every extraction has the same sources. The base of the comparison is the first one.
        let chain = warm_up::chain(&bases[0], counted_through, &settings, &sold)?;
        let days = match need.flatten().zip(settings.generated_stock.as_ref()) {
            Some((need, stock)) => {
                let Measured { factory, profile } = &need;
                let lead = warm_up::longest_lead(&bases[0], &settings, factory, profile)?;
                Some(StockDays {
                    is_low: stock.is_low(),
                    longest_lead: lead.unwrap_or(0),
                    covers,
                })
            }
            None => None,
        };
        let warm_up = warm_up::warning(settings.warm_up_days, chain, days.as_ref());
        warnings.extend(warm_up);
        let mut data = StartData {
            bases,
            conditions,
            cases,
            settings,
            basis,
            owners,
            context: changes.context,
            vendors,
            warnings: facts.into_iter().chain(warnings).collect(),
        };
        if let Some(((centers, limit_pct), shifts)) = centers {
            data.add_extra_hours(&centers, &shifts, limit_pct)?;
        }
        // The run makes the same plan again. The user learns now what it leaves out.
        let (warnings, lines) = data.check_case_charts()?;
        data.warnings.extend(warnings);
        Ok(Ok((data, chain, lines)))
    };
    let (mut data, chain, lines) = match progress.blocking(complete).await?? {
        Ok(complete) => complete,
        Err(faults) => {
            let problems = open_orders::problems(db, &faults).await?;
            return Err(error::unsupported_data(problems));
        }
    };
    let without_cost = lines_without_cost(&lines, &data.owners);
    data.warnings.extend(without_cost);
    let release = release_warnings(&data);
    data.warnings.extend(release);
    for text in &mut data.warnings {
        *text = message::with_lines(text, &data.owners);
    }
    for case in &mut data.cases {
        if let Some(fault) = &mut case.fault {
            *fault = message::with_lines(fault, &data.owners);
        }
    }
    Ok(ReadStart {
        rates: costs.rates,
        data,
        chain,
        orders,
        measured,
    })
}

/// Reads the factory and measures the need of the sales, without the parts that the orders have.
async fn measured(
    db: &mut PgConnection,
    settings: &RunSettings,
    timezone: &str,
    orders: Option<&GivenOrders>,
    snapshot: &PlanningSnapshot,
) -> Result<Measured, Error> {
    let factory = match orders.and_then(|orders| orders.factory.clone()) {
        Some(factory) => factory,
        None => Arc::new(given::read_factory(db, settings, timezone).await?),
    };
    let profile = if let Some(orders) = orders {
        Arc::clone(&orders.profile)
    } else {
        let sales = given::simulated_sales(snapshot, settings);
        Arc::new(DemandProfile::from_sales(&sales).map_err(given::stock_fault)?)
    };
    Ok(Measured { factory, profile })
}

/// Standard costs of the stored data for the range of the counted plans.
struct Costs {
    costed: PlanningSnapshot,
    costs: CostInput,
    standard: StandardCosts,
    /// Revisions from which a lot can be made.
    revisions: Vec<Uuid>,
    /// Last date of the costs.
    last: NaiveDate,
    vendors: Arc<VendorData>,
}

/// Reads the costs and collects every problem of the stored data.
///
/// The costs cover the counted plans of the stored data, and the date `through`.
async fn read_costs(
    db: &mut PgConnection,
    settings: &RunSettings,
    timezone: &str,
    longs: &mut [Long],
    through: Option<NaiveDate>,
    mut problems: Vec<DataProblem>,
    progress: &Arc<Progress>,
) -> Result<Costs, Error> {
    let first = &longs[0];
    problems.extend(undated_purchases(db, &first.snapshot).await?);

    // The costs belong to the counted days, so the extra days must not change them.
    let end_date = settings.end_date().unwrap_or(settings.start_date);
    let horizons = longs
        .iter()
        .flat_map(|long| long.horizons.range(..end_date));
    let last = horizons.map(|(_, date)| *date).max();
    let last = last.max(through).unwrap_or(settings.start_date);
    let costed = cost_snapshot(db, timezone, settings.start_date, last).await?;
    let costs = cost_input(db, &costed).await?;
    let (costed, costs, standard) = progress
        .blocking(move |_| {
            let standard = standard_costs(&costed, &costs);
            (costed, costs, standard)
        })
        .await?;
    let revisions = made_revisions(longs);
    let uncovered = longs.iter().flat_map(|long| &long.uncovered);
    problems.extend(missing_sources(uncovered, &costs.names));
    if let Err(errors) = &standard {
        problems.extend(revision_problem(db, errors, (settings.start_date, last)).await?);
    }
    problems.extend(missing_stations(db, &revisions).await?);
    match &standard {
        Ok(standard) => problems.extend(items_without_cost(&first.snapshot, standard, &costs)),
        Err(errors) => problems.extend(cost_problem(errors)),
    }
    if !problems.is_empty() {
        return Err(error::unsupported_data(problems));
    }
    let standard = standard.map_err(wamn_mrp::Error::from)?;
    if let Some((day, error)) = longs.iter_mut().find_map(|long| long.refused.take()) {
        return Err(error::plan_refused(day, error));
    }
    Ok(Costs {
        vendors: Arc::new(vendors::read(db, &costed, &costs).await?),
        costed,
        costs,
        standard,
        revisions,
        last,
    })
}

/// What a condition or the item settings changed for one case.
#[derive(Clone)]
struct Changed {
    horizons: Arc<BTreeMap<NaiveDate, NaiveDate>>,
    item_changes: Vec<ItemChange>,
    fault: Option<String>,
}

/// The changes of all cases.
struct Changes {
    context: ItemContext,
    /// Average demand of each condition.
    demands: Vec<AverageDemand>,
    /// One entry for each case. Absent means the stored data.
    cases: Vec<Option<Changed>>,
}

/// The data of all extractions with the costs of their range.
struct Read {
    longs: Vec<Long>,
    data: Costs,
    /// Last date that a changed case added to the range of the costs.
    through: Option<NaiveDate>,
}

/// What every read of the data needs.
struct Request<'a> {
    settings: &'a RunSettings,
    given: &'a Given,
    timezone: &'a str,
    start_at: DateTime<Utc>,
    counted: &'a [DataProblem],
    details: &'a SalesDetails,
    groups: &'a [Group],
    group_of: &'a [usize],
}

/// A date after the range of the data that a changed case needs.
#[derive(Debug, Clone, Copy)]
struct Need {
    /// Position of the case.
    case: usize,
    group: usize,
    date: NaiveDate,
    /// Whether a counted plan needs it. Otherwise only a plan of an extra day does.
    counted: bool,
}

/// Changes the cases and reads more data for those whose plans reach farther.
///
/// The data of a longer range can be wrong, for example after the end of a BOM revision.
/// Then only the cases that need this range fail, and the other ones keep the data of the
/// shorter range. If only the extra days of a case need it, they end early. The third value
/// has a warning for each such policy.
///
/// # Errors
///
/// Returns the errors of the database and of a stop.
async fn change_and_read_farther(
    db: &mut PgConnection,
    request: &Request<'_>,
    mut read: Read,
    progress: &Arc<Progress>,
) -> Result<(Read, Changes, Vec<String>), Error> {
    let settings = request.settings;
    let mut given_up = BTreeMap::new();
    let mut changes;
    loop {
        (read, changes) = change(request, read, progress).await?;
        let mut needs = needs(&changes.cases, request, &read);
        needs.retain(|need| {
            let known = |counted| given_up.contains_key(&(need.case, counted));
            !known(true) && !known(need.counted)
        });
        let dates: BTreeSet<_> = needs.iter().map(|need| need.date).collect();
        let dates: Vec<_> = dates.into_iter().collect();
        // A wrong record stays in every longer range. So search for the last date that fits,
        // because one read can take long.
        let (mut fits, mut fails) = (0, dates.len() + 1);
        let mut next = dates.len();
        let mut reason = String::new();
        while fits + 1 < fails {
            let within = needs.iter().filter(|need| need.date <= dates[next - 1]);
            let within: Vec<_> = within.copied().collect();
            match read_farther(db, request, &mut read, &within, progress).await {
                Ok(()) => fits = next,
                Err(error) if error.is_of_data() => {
                    fails = next;
                    reason = error.to_string();
                }
                Err(error) => return Err(error),
            }
            next = fits + (fails - fits) / 2;
        }
        if dates.is_empty() {
            break;
        }
        for need in needs {
            if dates
                .get(fails - 1)
                .is_some_and(|first| need.date >= *first)
            {
                given_up.insert((need.case, need.counted), (need.date, reason.clone()));
            }
        }
    }
    let mut warnings = BTreeSet::new();
    let conditions = settings.conditions.len();
    for ((case, counted), (date, reason)) in given_up {
        let Some(Some(changed)) = changes.cases.get_mut(case) else {
            continue;
        };
        if counted {
            changed.fault = Some(format!(
                "The changed data needs records until {date}. {reason}"
            ));
            continue;
        }
        // The planner refuses a day without a horizon, and the trial then ends there.
        let last = read.longs[request.group_of[case / conditions]]
            .snapshot
            .calc_horizon_date;
        Arc::make_mut(&mut changed.horizons).retain(|_, date| *date <= last);
        let policy = &settings.policies[case / conditions].name;
        warnings.insert(format!(
            "Policy {policy}: the extra days end early, because its plans need data until {date}. \
             {}",
            reason.lines().next().unwrap_or_default()
        ));
    }
    let mut texts = Vec::with_capacity(warnings.len());
    for warning in warnings {
        texts.push(message::readable(db, &warning).await);
    }
    Ok((read, changes, texts))
}

/// Applies the changes of all cases to this data.
async fn change(
    request: &Request<'_>,
    read: Read,
    progress: &Arc<Progress>,
) -> Result<(Read, Changes), Error> {
    let settings = request.settings.clone();
    let (group_of, details) = (request.group_of.to_vec(), request.details.clone());
    let work = move |progress: &Progress| {
        let Read { longs, data, .. } = &read;
        let changes = change_cases(&settings, longs, &group_of, &details, data, progress);
        (read, changes)
    };
    let (read, changes) = progress.blocking(work).await?;
    Ok((read, changes?))
}

/// Returns the dates after the range of the data that the changed cases need.
fn needs(cases: &[Option<Changed>], request: &Request<'_>, read: &Read) -> Vec<Need> {
    let settings = request.settings;
    let end_date = settings.end_date().unwrap_or(settings.start_date);
    let mut needs = Vec::new();
    for (case, changed) in cases.iter().enumerate() {
        let Some(changed) = changed else { continue };
        let group = request.group_of[case / settings.conditions.len()];
        let last = read.longs[group].snapshot.calc_horizon_date;
        let need = |date, counted| Need {
            case,
            group,
            date,
            counted,
        };
        let counted = changed.horizons.range(..end_date).map(|(_, date)| *date);
        let counted = counted.max();
        // The costs cover only the counted plans.
        let costs = last.min(read.data.last);
        needs.extend(counted.filter(|date| *date > costs).map(|d| need(d, true)));
        let all = changed.horizons.values().max().copied();
        let extra = all.filter(|date| *date > last && Some(*date) > counted);
        needs.extend(extra.map(|date| need(date, false)));
    }
    needs
}

/// Reads the data again with a range that covers these needs.
///
/// After an error the data is the same as before.
///
/// # Errors
///
/// Also returns an error if a plan of the stored data, which had no fault in the shorter
/// range, has one in the longer range.
async fn read_farther(
    db: &mut PgConnection,
    request: &Request<'_>,
    read: &mut Read,
    needs: &[Need],
    progress: &Arc<Progress>,
) -> Result<(), Error> {
    let mut wanted = BTreeMap::new();
    for need in needs {
        let last = read.longs[need.group].snapshot.calc_horizon_date;
        if need.date > last {
            let date = wanted.entry(need.group).or_insert(need.date);
            *date = need.date.max(*date);
        }
    }
    let counted = needs.iter().filter(|need| need.counted);
    let through = counted.map(|need| need.date).max().max(read.through);
    let mut before = Vec::with_capacity(wanted.len());
    let mut result = Ok(());
    for (index, date) in wanted {
        let group = &request.groups[index];
        match Box::pin(read_long(
            db,
            group,
            request.given,
            request.start_at,
            Some(date),
            progress,
        ))
        .await
        {
            Ok(long) => before.push((index, std::mem::replace(&mut read.longs[index], long))),
            Err(error) => {
                result = Err(error);
                break;
            }
        }
    }
    if result.is_ok() {
        result = check_farther(db, request, read, through, progress).await;
    }
    if result.is_err() {
        for (index, long) in before {
            read.longs[index] = long;
        }
    }
    result
}

/// Checks the stored plans in the longer range and reads its costs.
async fn check_farther(
    db: &mut PgConnection,
    request: &Request<'_>,
    read: &mut Read,
    through: Option<NaiveDate>,
    progress: &Arc<Progress>,
) -> Result<(), Error> {
    let mut settings = request.settings.clone();
    let late = shorten_extra_days(&mut read.longs, &mut settings);
    // The same end of the extra days as before is no new fault.
    if settings.max_extra_days < request.settings.max_extra_days
        && let Some(error) = late.and_then(|late| late.error(&read.data.costs.names))
    {
        return Err(error);
    }
    let data = Box::pin(read_costs(
        db,
        &settings,
        request.timezone,
        &mut read.longs,
        through,
        request.counted.to_vec(),
        progress,
    ))
    .await?;
    (read.data, read.through) = (data, through);
    Ok(())
}

/// Applies the changes of every case, calculates its horizons and validates it.
///
/// Nobody keeps the changed inputs, because each trial makes them again. A
/// problem of changed data belongs only to its case.
fn change_cases(
    settings: &RunSettings,
    longs: &[Long],
    group_of: &[usize],
    details: &SalesDetails,
    data: &Costs,
    progress: &Progress,
) -> Result<Changes, Error> {
    let conditions = &settings.conditions;
    let mut changes = Changes {
        context: ItemContext::default(),
        demands: vec![AverageDemand::default(); conditions.len()],
        cases: Vec::with_capacity(settings.cases()),
    };
    let changed = |policy| conditions.iter().any(|c| changes_inputs(policy, c));
    let mut bases = BTreeMap::new();
    for (group, policy) in group_of.iter().zip(&settings.policies) {
        // The average demand always needs one of them.
        if (bases.is_empty() || changed(policy)) && !bases.contains_key(group) {
            let snapshot = longs[*group].snapshot.clone();
            // The stations have no effect on the changes.
            bases.insert(*group, PlanningInputs::new(snapshot, details, Vec::new())?);
        }
    }
    changes.context = ItemContext::new(&data.costed, &data.standard)?;
    // The sales and the sources are the same in every extraction.
    if let Some(base) = bases.values().next() {
        changes.demands = demands(base, settings, &changes.context)?;
    }
    let end_date = settings.end_date().unwrap_or(settings.start_date);
    let last_date = settings.last_date().unwrap_or(end_date);
    let mut done = HashMap::<_, Changed>::new();
    for (group, policy) in group_of.iter().zip(&settings.policies) {
        for (condition, demand) in conditions.iter().zip(&changes.demands) {
            // Nobody uses the result of a stopped run.
            if progress.is_stopped() || !changes_inputs(policy, condition) {
                changes.cases.push(None);
                continue;
            }
            // The entries of the matrix differ only in their events.
            let key = (
                *group,
                &policy.item_settings,
                policy.replan_days,
                policy.vendor_choice,
                condition.data_key(),
            );
            if let Some(same) = done.get(&key) {
                changes.cases.push(Some(same.clone()));
                continue;
            }
            let (base, long) = (&bases[group], &longs[*group]);
            let seed = settings.seed;
            let items = (&changes.context, demand);
            let inputs = changed_inputs(base, policy, condition, seed, items, &data.vendors);
            let case = match inputs {
                Ok((inputs, item_changes)) => {
                    let days = &long.days[..long.days.partition_point(|(day, _)| *day < last_date)];
                    let days = days_at_start(&inputs.snapshot, days, end_date);
                    check_case(long, inputs, item_changes, (&days, end_date), progress)
                }
                Err(error) => Changed::refused(long, Vec::new(), &error),
            };
            done.insert(key, case.clone());
            changes.cases.push(Some(case));
        }
    }
    Ok(changes)
}

/// Calculates the average demand of each condition once for equal data.
fn demands(
    base: &PlanningInputs,
    settings: &RunSettings,
    context: &ItemContext,
) -> Result<Vec<AverageDemand>, SimError> {
    let mut done = HashMap::<_, AverageDemand>::new();
    let mut demands = Vec::with_capacity(settings.conditions.len());
    for condition in &settings.conditions {
        let key = condition.data_key();
        if let Some(same) = done.get(&key) {
            demands.push(same.clone());
            continue;
        }
        let demand = if condition.changes_data() {
            let mut inputs = base.clone();
            sim_core::conditions::apply(&mut inputs, condition, settings.seed)?;
            average_demand(&inputs, context, settings)?
        } else {
            average_demand(base, context, settings)?
        };
        done.insert(key, demand.clone());
        demands.push(demand);
    }
    Ok(demands)
}

impl Changed {
    fn refused(long: &Long, item_changes: Vec<ItemChange>, error: &dyn std::fmt::Display) -> Self {
        Self {
            horizons: Arc::clone(&long.horizons),
            item_changes,
            fault: Some(error.to_string()),
        }
    }
}

/// Calculates the horizons of these days for a changed case and validates its counted plans.
///
/// A plan of the extra days that MRP refuses ends only the extra days of a trial, so it is
/// no fault of the case.
fn check_case(
    long: &Long,
    inputs: PlanningInputs,
    item_changes: Vec<ItemChange>,
    (days, end_date): (&[(NaiveDate, NaiveDate)], NaiveDate),
    progress: &Progress,
) -> Changed {
    let horizons = match calculate(&inputs.snapshot, days, progress) {
        Ok(horizons) => horizons,
        Err(error) => return Changed::refused(long, item_changes, &error),
    };
    let counted = days.partition_point(|(day, _)| *day < end_date);
    let dates = days.iter().map(|(day, _)| *day);
    let mut case = Long {
        hours: Default::default(),
        snapshot: inputs.snapshot,
        horizons: Arc::new(dates.zip(horizons).collect()),
        days: Arc::clone(&long.days),
        warnings: Vec::new(),
        uncovered: BTreeMap::new(),
        refused: None,
    };
    check_plans(&mut case, &days[..counted], progress);
    let fault = case.refused.take().map(|(day, error)| {
        let items = refused_items(&case.snapshot);
        format!("MRP refuses the changed data for the plan of {day}: {items}{error}")
    });
    Changed {
        horizons: case.horizons,
        item_changes,
        fault,
    }
}

/// Names the first items whose changed values break a rule of MRP.
///
/// The text ends before the first error of MRP. It is empty if the error has no item.
fn refused_items(snapshot: &PlanningSnapshot) -> String {
    let faults = catalog_faults(snapshot).unwrap_or_default().into_iter();
    // The sources of a plan depend on its date and not on a setting.
    let faults = faults.filter(|fault| !fault.error.is_missing_route());
    let nodes: BTreeSet<_> = faults.map(|fault| fault.node).collect();
    let items = snapshot.policies.iter().filter(|row| {
        nodes.contains(&NodeKey {
            item_id: row.item_id.clone(),
            site_location_id: row.site_location_id.clone(),
        })
    });
    let names = items.map(|row| row.durable_key.replace('\0', " at "));
    let texts = ("item is not valid", "items are not valid");
    problems::named(names, texts).map_or_else(String::new, |(_, text)| format!("{text} "))
}

/// Returns the first instant of the local day.
async fn midnight(
    db: &mut PgConnection,
    timezone: &str,
    date: NaiveDate,
) -> Result<DateTime<Utc>, Error> {
    let at = sqlx::query_scalar(concat!("SELECT ", wamn_mrp::day_start_sql!("$1", "$2")))
        .bind(date)
        .bind(timezone)
        .fetch_one(db)
        .await?;
    Ok(at)
}

async fn read_long(
    db: &mut PgConnection,
    group: &Group,
    given: &Given,
    start_at: DateTime<Utc>,
    through: Option<NaiveDate>,
    progress: &Arc<Progress>,
) -> Result<Long, Error> {
    let display = u64::from(group.settings.display_horizon_days);
    let mut days = Vec::with_capacity(group.days.len());
    for day in &group.days {
        let shown = day.checked_add_days(Days::new(display));
        days.push((
            *day,
            shown.ok_or_else(|| error::out_of_range("the display horizon"))?,
        ));
    }
    let days = Arc::new(days);
    let end_date = group.end_date;
    let mut options = group.settings.options(start_at, given.rows.clone());
    options.read_through = days.last().map(|(_, shown)| *shown).max(through);
    loop {
        let (mut read, hours) = wamn_mrp::extract::extract_with_work(
            db,
            &options,
            &given.sales_date,
            group.keep_operations,
        )
        .await?;
        if options.rows.without_stock {
            read.snapshot.opening_stock.clone_from(&given.stock);
        }
        let shared = days.clone();
        let step = move |progress: &Progress| check_range(read, &shared, end_date, progress);
        match progress.blocking(step).await?? {
            Range::Covered(mut long) => {
                long.hours = hours;
                return Ok(*long);
            }
            Range::TooShort(needed) => options.read_through = Some(needed),
        }
    }
}

enum Range {
    Covered(Box<Long>),
    /// The snapshot must cover this date.
    TooShort(NaiveDate),
}

/// Calculates the horizons that the start needs and validates their plans.
fn check_range(
    read: Extracted,
    days: &Arc<Vec<(NaiveDate, NaiveDate)>>,
    end_date: NaiveDate,
    progress: &Progress,
) -> Result<Range, SimError> {
    let mut long = Long {
        hours: Default::default(),
        snapshot: read.snapshot,
        horizons: Arc::default(),
        days: Arc::clone(days),
        warnings: read.warnings,
        uncovered: BTreeMap::new(),
        refused: None,
    };
    // The simulation writes no rows of a plan, so their limit has no meaning here.
    long.snapshot.max_plan_rows = None;
    let covered = long.snapshot.calc_horizon_date;
    let needed = |horizons: &[NaiveDate]| {
        let last = horizons.iter().copied().max();
        last.filter(|date| *date > covered)
    };
    // The last days need the longest range in most catalogs.
    let last = &days[days.len().saturating_sub(7)..];
    if let Some(date) = needed(&calculate(&long.snapshot, last, progress)?) {
        return Ok(Range::TooShort(date));
    }
    let some = days_at_start(&long.snapshot, days, end_date);
    for part in [&some, &**days] {
        let horizons = calculate(&long.snapshot, part, progress)?;
        if let Some(date) = needed(&horizons) {
            return Ok(Range::TooShort(date));
        }
        let dates = part.iter().map(|(day, _)| *day);
        long.horizons = Arc::new(dates.zip(horizons).collect());
        long.refused = None;
        check_plans(&mut long, part, progress);
        if !skips_a_refused_plan(&long, days) {
            break;
        }
    }
    Ok(Range::Covered(Box::new(long)))
}

/// Returns the planning days whose horizon the start needs.
///
/// These are the counted days and the first and the last extra day. A source that ends in
/// the extra days adds its last day and the day after it. Between two such ends, a later
/// day has all sources of an earlier one, so it never has an earlier horizon. The last
/// day then shows that the snapshot covers all of them. The planner calculates the others
/// only for a trial that uses them.
fn days_at_start(
    snapshot: &PlanningSnapshot,
    days: &[(NaiveDate, NaiveDate)],
    end_date: NaiveDate,
) -> Vec<(NaiveDate, NaiveDate)> {
    let counted = days.partition_point(|(day, _)| *day < end_date);
    let mut places: BTreeSet<usize> = (0..=counted).chain(days.len().checked_sub(1)).collect();
    for source in snapshot.sources.iter().filter(|source| source.active) {
        if let Some(end) = source.expiration_date.filter(|end| *end >= end_date) {
            let next = days.partition_point(|(day, _)| *day <= end);
            places.extend([next.saturating_sub(1), next]);
        }
    }
    let places = places.into_iter().filter_map(|place| days.get(place));
    places.copied().collect()
}

/// Whether the plan before the first refused one was not checked.
///
/// A source that starts in the extra days can be wrong. The first plan with this source is
/// then between two checked days.
fn skips_a_refused_plan(long: &Long, days: &[(NaiveDate, NaiveDate)]) -> bool {
    let refused = long.refused.iter().map(|(day, _)| *day);
    let first = refused
        .chain(long.uncovered.values().map(|(day, _)| *day))
        .min();
    let before = |first| days[..days.partition_point(|(day, _)| *day < first)].last();
    first
        .and_then(before)
        .is_some_and(|(day, _)| !long.horizons.contains_key(day))
}

/// Validates the data with the dates of every plan, as each plan does.
///
/// An item can lose its last source during the run, or have no source between
/// two others. Only the valid sources differ between two plans, so plans with
/// the same sources need one check. The snapshot then has the dates of the
/// first plan and still covers the complete range.
fn check_plans(long: &mut Long, days: &[(NaiveDate, NaiveDate)], progress: &Progress) {
    let data = &mut long.snapshot;
    let through = data.calc_horizon_date;
    let sources = data.sources.iter().enumerate();
    let dated: Vec<usize> = sources
        .filter(|(_, row)| row.effective_date.is_some() || row.expiration_date.is_some())
        .map(|(place, _)| place)
        .collect();
    let mut checked = BTreeSet::new();
    let mut uncovered = BTreeMap::new();
    for (day, shown) in days {
        if progress.is_stopped() {
            return;
        }
        (data.snapshot_date, data.display_horizon_date) = (*day, *shown);
        data.calc_horizon_date = long.horizons[day];
        let valid = dated.iter().copied();
        let valid = valid.filter(|place| graph::intersects_horizon(&data.sources[*place], data));
        if !checked.insert(valid.collect::<Vec<_>>()) {
            continue;
        }
        let Err(error) = mrp_core::validate(data) else {
            continue;
        };
        for fault in catalog_faults(data).unwrap_or_default() {
            // A fault with a record belongs to an existing source.
            if fault.record.is_none() && fault.error.is_missing_route() {
                uncovered.entry(fault.node).or_insert(*day);
            }
        }
        let known = error
            .node()
            .is_some_and(|node| uncovered.contains_key(node));
        if !(known && error.is_missing_route()) {
            long.refused.get_or_insert((*day, error));
        }
    }
    if let Some((day, shown)) = days.first() {
        (data.snapshot_date, data.display_horizon_date) = (*day, *shown);
    }
    data.calc_horizon_date = through;
    long.uncovered = nearest_sources(data, uncovered);
}

/// Plans of the extra days that MRP refuses.
struct LatePlans {
    uncovered: BTreeMap<NodeKey, (NaiveDate, String)>,
    refused: Option<(NaiveDate, PlanError)>,
}

impl LatePlans {
    /// Returns the error that describes these plans.
    fn error(self, names: &cost_core::Names) -> Option<Error> {
        if let Some(problem) = missing_sources(&self.uncovered, names) {
            return Some(error::unsupported_data(vec![problem]));
        }
        let (day, error) = self.refused?;
        Some(error::plan_refused(day, error))
    }
}

/// Ends the extra days before the first plan that MRP refuses.
///
/// Only the plans of the counted days can prevent the run.
fn shorten_extra_days(longs: &mut [Long], settings: &mut RunSettings) -> Option<LatePlans> {
    let end_date = settings.end_date()?;
    let mut late = LatePlans {
        uncovered: BTreeMap::new(),
        refused: None,
    };
    for long in longs {
        let uncovered = &mut long.uncovered;
        let rows = uncovered.extract_if(.., |_, (day, _)| *day >= end_date);
        for (node, row) in rows {
            let first = late.uncovered.entry(node).or_insert_with(|| row.clone());
            *first = row.min(first.clone());
        }
        let refused = long.refused.take_if(|(day, _)| *day >= end_date);
        let days = refused.into_iter().chain(late.refused.take());
        late.refused = days.min_by_key(|(day, _)| *day);
    }
    let days = late.uncovered.values().map(|(day, _)| *day);
    let first = days.chain(late.refused.iter().map(|(day, _)| *day)).min()?;
    // The last extra day is the day before this plan.
    let days = first.signed_duration_since(end_date).num_days();
    let days = u32::try_from(days).unwrap_or(0);
    settings.max_extra_days = settings.max_extra_days.min(days);
    Some(late)
}

/// Warns if the extra days have no new work, because then the open lines ship too easily.
///
/// Without a sale in the counted days no trial needs extra days.
fn no_later_need(longs: &[Long], settings: &RunSettings) -> Option<String> {
    let (counted_from, end_date) = settings.counted_from().zip(settings.end_date())?;
    // A need after this date is not read, because it changes no plan.
    let read = longs.iter().map(|long| long.snapshot.calc_horizon_date);
    let read = read.min()?;
    let needs = longs.iter().flat_map(|long| &long.snapshot.demands);
    let needs = needs.filter(|row| row.quantity > Decimal::ZERO);
    let later = needs.clone().any(|row| row.need_date >= end_date);
    let counted = needs.map(|row| row.need_date);
    let counted = counted.filter(|date| (counted_from..end_date).contains(date));
    let used = settings.max_extra_days > 0 && counted.count() > 0;
    (used && !later).then(|| {
        format!(
            "No sale and no forecast is due from {end_date} through {read}. The factory gets no \
             new work in the extra days, so open lines can ship earlier than with later sales."
        )
    })
}

/// Describes the last source before and the first one after a plan without a source.
fn nearest_sources(
    snapshot: &PlanningSnapshot,
    uncovered: BTreeMap<NodeKey, NaiveDate>,
) -> BTreeMap<NodeKey, (NaiveDate, String)> {
    let policies = snapshot.policies.iter().filter(|policy| policy.phantom);
    let phantoms: BTreeSet<_> = policies
        .map(|policy| (&policy.item_id, &policy.site_location_id))
        .collect();
    let mut sources = BTreeMap::<_, Vec<_>>::new();
    for source in snapshot.sources.iter().filter(|source| source.active) {
        let key = (&source.item_id, &source.site_location_id);
        // Only a BOM can replace a phantom.
        if source.source_type == SourceType::Make || !phantoms.contains(&key) {
            sources.entry(key).or_default().push(source);
        }
    }
    let describe = |node: &NodeKey, day: NaiveDate| {
        let key = (&node.item_id, &node.site_location_id);
        let rows = sources.get(&key).map(Vec::as_slice).unwrap_or_default();
        let ends = rows.iter().filter_map(|source| source.expiration_date);
        let starts = rows.iter().filter_map(|source| source.effective_date);
        let last = ends.filter(|end| *end < day).max();
        match (last, starts.filter(|start| *start > day).min()) {
            (None, None) if phantoms.contains(&key) => "no make source".into(),
            (None, None) => "no source".into(),
            (Some(last), None) => format!("last source ends on {last}"),
            (None, Some(next)) => format!("first source starts on {next}"),
            (Some(last), Some(next)) => {
                format!("source ends on {last}, next source starts on {next}")
            }
        }
    };
    let rows = uncovered.into_iter();
    rows.map(|(node, day)| {
        let text = describe(&node, day);
        (node, (day, text))
    })
    .collect()
}

/// Calculates the horizon of every day, on all processors.
///
/// Dates are missing if the run stops. Nobody uses the result then.
fn calculate(
    snapshot: &PlanningSnapshot,
    days: &[(NaiveDate, NaiveDate)],
    progress: &Progress,
) -> Result<Vec<NaiveDate>, SimError> {
    let processors = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let size = days.len().div_ceil(processors).max(1);
    let parts: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = days
            .chunks(size)
            .map(|part| {
                let part = part.iter().copied();
                let part = part.take_while(|_| !progress.is_stopped());
                scope.spawn(|| horizon::calculation_horizons(snapshot, part))
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| match thread.join() {
                Ok(result) => result,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    let mut horizons = Vec::with_capacity(days.len());
    for part in parts {
        horizons.extend(part?);
    }
    Ok(horizons)
}

// ---- Checks ----

/// Finds open purchases that never arrive in the simulation.
async fn undated_purchases(
    db: &mut PgConnection,
    snapshot: &PlanningSnapshot,
) -> Result<Option<DataProblem>, Error> {
    let rows = purchases(db, snapshot, |date| date.is_none()).await?;
    let texts = (
        "open purchase has no receipt date and never arrives",
        "open purchases have no receipt date and never arrive",
    );
    Ok(DataProblem::named(
        DataProblemCode::UndatedPurchases,
        rows.into_iter().map(|(number, _)| number),
        texts,
    ))
}

/// Names the open purchases that [PlanningInputs::new] moves to the start date.
async fn late_purchases(
    db: &mut PgConnection,
    snapshot: &PlanningSnapshot,
) -> Result<Option<String>, Error> {
    let start = snapshot.snapshot_date;
    let rows = purchases(db, snapshot, |date| date.is_some_and(|date| date < start)).await?;
    let names = rows
        .into_iter()
        .filter_map(|(number, date)| Some(format!("{number} ({})", date?)));
    let one =
        format!("open purchase is past its receipt date and is expected on the start date {start}");
    let several = format!(
        "open purchases are past their receipt date and are expected on the start date {start}"
    );
    Ok(problems::named(names, (&*one, &*several)).map(|(_, sentence)| sentence))
}

/// Returns the number and the receipt date of the open purchases with a chosen date.
async fn purchases(
    db: &mut PgConnection,
    snapshot: &PlanningSnapshot,
    is_chosen: impl Fn(Option<NaiveDate>) -> bool,
) -> Result<Vec<(String, Option<NaiveDate>)>, Error> {
    let rows = snapshot.supplies.iter().filter(|row| {
        matches!(
            row.supply_type,
            SupplyType::PurchaseOrderLine | SupplyType::PurchaseOrderLineRelease
        ) && is_chosen(row.fixed_receipt_date)
    });
    let dates: BTreeMap<Uuid, Option<NaiveDate>> = rows
        .filter_map(|row| Some((Uuid::try_parse(&row.id.0).ok()?, row.fixed_receipt_date)))
        .collect();
    if dates.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = dates.keys().copied().collect();
    let numbers: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, number FROM purchase_order_line WHERE id = ANY($1)
         UNION ALL SELECT id, number FROM purchase_order_line_release WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    let numbers = numbers.into_iter();
    Ok(numbers.map(|(id, number)| (number, dates[&id])).collect())
}

/// Names the items that MRP plans, but without a valid source for one of the plans.
///
/// Such a plan fails, also if nobody needs the item.
fn missing_sources<'a>(
    uncovered: impl IntoIterator<Item = (&'a NodeKey, &'a (NaiveDate, String))>,
    names: &cost_core::Names,
) -> Option<DataProblem> {
    let mut found = BTreeMap::new();
    for (node, plan) in uncovered {
        let first = found.entry(node).or_insert(plan);
        *first = plan.min(*first);
    }
    let rows = found.into_iter().map(|(node, (day, dates))| {
        let item = number(&names.items, &node.item_id);
        let site = number(&names.sites, &node.site_location_id);
        format!("{item} at {site} (plan of {day}, {dates})")
    });
    let texts = (
        "item has no valid source for a plan of the run",
        "items have no valid source for a plan of the run",
    );
    DataProblem::named(DataProblemCode::MissingSource, rows, texts)
}

/// Finds stock and purchases without a standard cost.
fn items_without_cost(
    snapshot: &PlanningSnapshot,
    standard: &StandardCosts,
    costs: &CostInput,
) -> Option<DataProblem> {
    let stock = snapshot.opening_stock.iter().map(|row| &row.node);
    let orders = snapshot.supplies.iter().map(|row| &row.node);
    let missing = stock.chain(orders).filter(|node| {
        let node = NodeKey {
            item_id: node.item_id.clone(),
            site_location_id: node.site_location_id.clone(),
        };
        !standard.preferred.contains_key(&node)
    });
    let texts = (
        "item in stock or on order has no source and so no estimated cost",
        "items in stock or on order have no source and so no estimated cost",
    );
    let names = missing.map(|node| place(&costs.names, node));
    DataProblem::named(DataProblemCode::StockWithoutCost, names, texts)
}

fn number<'a>(names: &'a BTreeMap<ExtKey, cost_core::Name>, id: &'a ExtKey) -> &'a str {
    names.get(id).map_or(&id.0, |name| &name.number)
}

fn place(names: &cost_core::Names, node: &PoolNodeKey) -> String {
    let item = number(&names.items, &node.item_id);
    let site = number(&names.sites, &node.site_location_id);
    format!("{item} at {site}")
}

/// Returns all problems of the standard cost as one error.
pub(crate) async fn cost_faults(
    db: &mut PgConnection,
    errors: &CostErrors,
    range: (NaiveDate, NaiveDate),
) -> Result<Error, Error> {
    let mut problems = Vec::new();
    problems.extend(revision_problem(db, errors, range).await?);
    problems.extend(cost_problem(errors));
    Ok(error::unsupported_data(problems))
}

/// Repeats the problems of the standard cost, except those of [revision_problem].
fn cost_problem(errors: &CostErrors) -> Option<DataProblem> {
    let faults = errors.faults().iter();
    let faults = faults.filter(|fault| fault.code != CostFaultCode::MissingRevision);
    let shown = faults.clone().take(problems::SHOWN);
    let sentences: Vec<_> = shown.map(|fault| fault.message.clone()).collect();
    DataProblem::sentences(DataProblemCode::Cost, faults.count(), &sentences)
}

/// Names the known revisions of each make source without a single BOM revision.
///
/// The standard cost covers all sources and all days of the run, so it already
/// found these sources.
async fn revision_problem(
    db: &mut PgConnection,
    errors: &CostErrors,
    (start, end): (NaiveDate, NaiveDate),
) -> Result<Option<DataProblem>, Error> {
    let faults = errors.faults().iter();
    let faults = faults.filter(|fault| fault.code == CostFaultCode::MissingRevision);
    let mut sentences = Vec::new();
    for fault in faults.clone().take(problems::SHOWN) {
        let (Some(source), Some(item), Some(site)) =
            (&fault.item_source_id, &fault.item, &fault.site)
        else {
            continue;
        };
        let revisions: Vec<String> = sqlx::query_scalar(
            "SELECT r.number FROM item_source s
             JOIN bom_revision r ON r.bom_id = s.bom_id AND r.site_location_id = s.site_location_id
              AND (s.bom_revision_id IS NULL OR r.id = s.bom_revision_id)
             WHERE s.id = $1::text::uuid ORDER BY r.number",
        )
        .bind(&source.0)
        .fetch_all(&mut *db)
        .await?;
        let known = match &revisions[..] {
            [] => "It has none.".to_owned(),
            [one] => format!("Its only revision is {one}."),
            all => format!("Its revisions are {}.", all.join(", ")),
        };
        sentences.push(format!(
            "Item {} at site {} needs exactly one active BOM revision that is valid from {start} to {end}. {known}",
            item.item, site.site,
        ));
    }
    Ok(DataProblem::sentences(
        DataProblemCode::BomRevision,
        faults.count(),
        &sentences,
    ))
}

/// Finds work centers without an active station.
///
/// An operation with its own resource requirement does not use the stations
/// of its work center.
async fn missing_stations(
    db: &mut PgConnection,
    revisions: &[Uuid],
) -> Result<Option<DataProblem>, Error> {
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH station AS ({STATIONS})
         SELECT c.number, min(o.number) FROM bom_operation o
         JOIN bom_operation_status s ON s.id = o.status_id
         JOIN work_center c ON c.id = o.work_center_id
         WHERE o.bom_revision_id = ANY($1) AND s.code = 'active'
           AND NOT EXISTS (SELECT FROM station WHERE work_center_id = c.id)
           AND NOT EXISTS (SELECT FROM sched_bom_operation_resource_req
                           WHERE bom_operation_id = o.id)
         GROUP BY c.id, c.number"
    )))
    .bind(revisions)
    .fetch_all(db)
    .await?;
    Ok(station_problem(rows))
}

/// Finds work centers whose stations have no open time in the whole schedule.
async fn closed_stations(
    db: &mut PgConnection,
    schedule: &StaticSchedule,
) -> Result<Option<DataProblem>, Error> {
    let open: BTreeSet<_> = schedule
        .calendars
        .iter()
        .filter(|row| !row.intervals.is_empty())
        .map(|row| &row.calendar_id)
        .collect();
    let open: BTreeSet<_> = schedule
        .resources
        .iter()
        .filter(|row| open.contains(&row.calendar_id))
        .map(|row| &row.id)
        .collect();
    let groups: BTreeSet<_> = schedule
        .resource_groups
        .iter()
        .filter(|row| row.member_resource_ids.iter().any(|id| open.contains(id)))
        .map(|row| &row.id)
        .collect();
    let closed = schedule.operations.values().flatten().filter(|step| {
        !step.requirements.iter().any(|row| {
            row.is_primary
                && match &row.selector {
                    ResourceSelector::Specific(id) => open.contains(id),
                    ResourceSelector::Group { group_id, .. } => groups.contains(group_id),
                }
        })
    });
    let closed: Vec<_> = closed
        .filter_map(|step| Uuid::try_parse(&step.op_id.0).ok())
        .collect();
    let rows = sqlx::query_as(
        "SELECT c.number, min(o.number) FROM bom_operation o
         JOIN work_center c ON c.id = o.work_center_id
         WHERE o.id = ANY($1) GROUP BY c.id, c.number",
    )
    .bind(closed)
    .fetch_all(db)
    .await?;
    Ok(station_problem(rows))
}

/// Names each work center with one of its operations.
fn station_problem(rows: Vec<(String, String)>) -> Option<DataProblem> {
    let rows = rows.into_iter();
    let names = rows.map(|(center, step)| format!("{center} (operation {step})"));
    let texts = (
        "work center has no active station with open time, so nobody can work there",
        "work centers have no active station with open time, so nobody can work there",
    );
    DataProblem::named(DataProblemCode::ClosedWorkCenters, names, texts)
}

// ---- Parts of the factory ----

/// Revisions from which a lot can be made. Phantoms need no route.
fn made_revisions(longs: &[Long]) -> Vec<Uuid> {
    let mut revisions = BTreeSet::new();
    for long in longs {
        let policies = long.snapshot.policies.iter();
        let phantoms: BTreeSet<_> = policies
            .filter(|policy| policy.phantom)
            .map(|policy| (&policy.item_id, &policy.site_location_id))
            .collect();
        for source in &long.snapshot.sources {
            if !phantoms.contains(&(&source.item_id, &source.site_location_id)) {
                let id = source.bom_revision_id.as_ref();
                revisions.extend(id.and_then(|id| Uuid::try_parse(&id.0).ok()));
            }
        }
    }
    revisions.into_iter().collect()
}

/// Days after the last extra day in which a transfer can arrive and leave processing.
fn margin_days(snapshot: &PlanningSnapshot, conditions: &[Condition]) -> u32 {
    let transfers = snapshot.sources.iter();
    let transfers = transfers.filter(|source| source.source_type == SourceType::Transfer);
    // The calendars cover the slowest condition.
    let transit = transfers.flat_map(|source| {
        let stored = source.lead_time_days;
        let days = conditions.iter().map(move |condition| {
            let change = condition.transfer_days;
            change.map_or(stored, |change| change.days(stored))
        });
        days.chain([stored])
    });
    let processing = snapshot.policies.iter().map(|p| p.gr_processing_days);
    // One working day in each week, and a year of closed days.
    let processing = processing.max().unwrap_or(0).saturating_mul(7);
    transit
        .max()
        .unwrap_or(0)
        .saturating_add(processing)
        .saturating_add(CLOSED_DAYS)
        .min(MAX_MARGIN_DAYS)
}

fn clock(start_date: NaiveDate, schedule: &StaticSchedule) -> Result<SimClock, Error> {
    // Keep the scheduler's date indices, including skipped dates.
    let days = schedule.local_days.iter().map(|local| ClockDay {
        first_midnight_at: local.start_at,
        local: *local,
    });
    let cutoffs = schedule.receiving_cutoffs.iter();
    let cutoffs = cutoffs.map(|(site, list)| (ExtKey(site.0.clone()), list.clone()));
    Ok(SimClock::new(
        start_date,
        days.collect(),
        cutoffs.collect(),
    )?)
}

/// Reads the work centers by number and site, and the usable percent of the system.
async fn center_facts(
    db: &mut PgConnection,
) -> Result<(BTreeMap<CenterName, CenterFacts>, Decimal), Error> {
    let rows: Vec<(String, String, Uuid, Option<Decimal>)> = sqlx::query_as(
        "SELECT w.number, s.number, w.id, w.capacity_limit_pct
         FROM work_center w JOIN location s ON s.id = w.site_location_id",
    )
    .fetch_all(&mut *db)
    .await?;
    let limit_pct = sqlx::query_scalar("SELECT capacity_limit_pct FROM system_setting")
        .fetch_one(db)
        .await?;
    let rows = rows.into_iter().map(|(number, site, id, limit_pct)| {
        let id = ExtKey(id.to_string());
        ((number, site), CenterFacts { id, limit_pct })
    });
    Ok((rows.collect(), limit_pct))
}

/// Open time of each station for each work center that uses it.
async fn stations(
    db: &mut PgConnection,
    schedule: &StaticSchedule,
) -> Result<Vec<StationCalendar>, Error> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{STATIONS} ORDER BY w.id, r.id"
    )))
    .fetch_all(db)
    .await?;
    let calendars: BTreeMap<_, _> = schedule
        .calendars
        .iter()
        .map(|row| (&row.calendar_id, &row.intervals))
        .collect();
    let resources: BTreeMap<_, _> = schedule
        .resources
        .iter()
        .map(|row| (row.id.0.as_str(), row))
        .collect();
    let mut stations = Vec::with_capacity(rows.len());
    for (center, resource) in rows {
        let resource = resource.to_string();
        if let Some(row) = resources.get(resource.as_str())
            && let Some(open) = calendars.get(&row.calendar_id)
        {
            stations.push(StationCalendar {
                station: row.id.clone(),
                work_center_id: ExtKey(center.to_string()),
                open: (*open).clone(),
            });
        }
    }
    Ok(stations)
}

pub(crate) async fn sales_details(db: &mut PgConnection) -> Result<SalesDetails, Error> {
    let releases: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT id, sales_order_line_id FROM sales_order_line_release")
            .fetch_all(&mut *db)
            .await?;
    let undated: Vec<Uuid> = sqlx::query_scalar(
        "SELECT l.id FROM sales_order_line l
         JOIN sales_order h ON h.id = l.sales_order_id
         JOIN sales_order_status hs ON hs.id = h.status_id
         JOIN sales_order_line_status ls ON ls.id = l.status_id
         WHERE hs.open AND ls.open AND l.promised_at IS NULL AND l.requested_at IS NULL",
    )
    .fetch_all(db)
    .await?;
    let key = |id: Uuid| ExtKey(id.to_string());
    Ok(SalesDetails {
        release_lines: releases
            .into_iter()
            .map(|(release, line)| (key(release), key(line)))
            .collect(),
        undated: undated
            .into_iter()
            .map(|id| DemandRef::SalesOrderLine(key(id)))
            .collect(),
    })
}

/// Reads the order, the customer and the numbers of each open sales line of the snapshots.
///
/// A database can have many years of finished orders, so do not read all lines.
async fn owners(
    db: &mut PgConnection,
    longs: &[Long],
    details: &SalesDetails,
) -> Result<BTreeMap<ExtKey, SalesLineOwner>, Error> {
    let demands = longs.iter().flat_map(|long| &long.snapshot.demands);
    let lines: BTreeSet<_> = demands
        .filter(|row| row.quantity > Decimal::ZERO)
        .filter_map(|row| match &row.demand {
            DemandRef::SalesOrderLine(line) => Some(line),
            DemandRef::SalesOrderLineRelease(release) => details.release_lines.get(release),
            _ => None,
        })
        .filter_map(|line| Uuid::try_parse(&line.0).ok())
        .collect();
    let lines: Vec<_> = lines.into_iter().collect();
    let rows: Vec<(Uuid, Uuid, Uuid, String, String)> = sqlx::query_as(
        "SELECT l.id, h.id, h.customer_id, h.number, l.number
         FROM sales_order_line l JOIN sales_order h ON h.id = l.sales_order_id
         WHERE l.id = ANY($1)",
    )
    .bind(&lines)
    .fetch_all(db)
    .await?;
    let rows = rows
        .into_iter()
        .map(|(line, order, customer, number, line_number)| {
            let owner = SalesLineOwner {
                sales_order_id: ExtKey(order.to_string()),
                customer_id: ExtKey(customer.to_string()),
                numbers: Some((number, line_number)),
            };
            (ExtKey(line.to_string()), owner)
        });
    Ok(rows.collect())
}

/// Names the sales lines whose value nobody can calculate.
fn lines_without_cost(
    lines: &[ExtKey],
    owners: &BTreeMap<ExtKey, SalesLineOwner>,
) -> Option<String> {
    let numbers = lines
        .iter()
        .filter_map(|id| owners.get(id)?.numbers.clone());
    let numbers = numbers.map(|(_, line)| line);
    let texts = (
        "sales line has no estimated cost, so the values of late sales leave it out",
        "sales lines have no estimated cost, so the values of late sales leave them out",
    );
    problems::named(numbers, texts).map(|(_, sentence)| sentence)
}

async fn pools(db: &mut PgConnection) -> Result<BTreeMap<ExtKey, String>, Error> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as("SELECT id, number FROM demand_pool")
        .fetch_all(db)
        .await?;
    let rows = rows.into_iter();
    Ok(rows
        .map(|(id, number)| (ExtKey(id.to_string()), number))
        .collect())
}

/// Finds the operation of every BOM line of the snapshots.
async fn route_lines(
    db: &mut PgConnection,
    longs: &[Long],
    schedule: &StaticSchedule,
) -> Result<std::collections::HashMap<ExtKey, RouteLine>, Error> {
    let boms = longs.iter().flat_map(|long| &long.snapshot.boms);
    let revisions: BTreeSet<_> = boms
        .filter_map(|bom| Uuid::try_parse(&bom.id.0).ok())
        .collect();
    let revisions: Vec<_> = revisions.into_iter().collect();
    let rows: Vec<(Uuid, String, Uuid, Uuid)> = sqlx::query_as(
        "SELECT l.id, l.number, o.id, o.bom_revision_id
         FROM bom_operation_line l JOIN bom_operation o ON o.id = l.bom_operation_id
         WHERE o.bom_revision_id = ANY($1)",
    )
    .bind(&revisions)
    .fetch_all(db)
    .await?;
    let mut places = BTreeMap::new();
    for route in schedule.operations.values() {
        for (index, step) in route.iter().enumerate() {
            places.insert(step.op_id.0.as_str(), index);
        }
    }
    let rows = rows.into_iter().map(|(line, number, operation, revision)| {
        let row = RouteLine {
            bom_revision_id: ExtKey(revision.to_string()),
            // A phantom has no route here. Its parts go to the first operation.
            operation: places
                .get(operation.to_string().as_str())
                .copied()
                .unwrap_or(0),
            durable_key: number.into(),
        };
        (ExtKey(line.to_string()), row)
    });
    Ok(rows.collect())
}

#[sqlx::test(migrations = "../../migrations")]
async fn casey_clock(mut db: sqlx::pool::PoolConnection<sqlx::Postgres>) -> anyhow::Result<()> {
    sqlx::query("UPDATE system_setting SET timezone='Antarctica/Casey'")
        .execute(&mut *db)
        .await?;
    let schedule = static_on(
        &mut db,
        "2010-03-03T13:00:00Z".parse()?,
        "2010-03-06T16:00:00Z".parse()?,
        &[],
    )
    .await?;
    let clock = clock("2010-03-04".parse()?, &schedule)?;
    assert_eq!(clock.day("2010-03-05".parse()?)?.first_midnight_at.0, 86400);
    Ok(())
}
