//! Extra hours of work centers in the factory, the plans and the results of a policy.
//!
//! The stored shifts never change. A policy without extra hours shares the factory and the
//! costs of all others.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{CapacityDay, ExtKey};
use rust_decimal::Decimal;
use sched_core::{PreExpandedCalendar, SchedTime, StoredShifts, TimeInterval, longer_shifts};

use crate::basis::CostBasis;
use crate::input::{FactoryData, PlanningInputs, StartData};
use crate::settings::Policy;
use crate::{SimError, error};

/// Seconds of a week.
const WEEK_S: i64 = 604_800;

/// A work center that a policy names, by its number and the number of its site.
pub type CenterName = (String, String);

/// What the extra hours need to know about a work center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CenterFacts {
    /// Its key in the start data.
    pub id: ExtKey,
    /// Its own usable percent of the open hours. It wins over the policy.
    pub limit_pct: Option<Decimal>,
}

/// The stored shifts of all calendars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShiftCalendars {
    /// The shifts of each calendar of the schedule.
    pub by_calendar: BTreeMap<sched_core::ExtKey, StoredShifts>,
    /// End of the open time that the schedule has. The clock can go on after it.
    pub end_at: SchedTime,
}

/// The factory, the open hours and the hours of MRP of a policy with extra hours.
#[derive(Debug, Clone)]
pub struct LongerHours {
    pub(crate) factory: Arc<FactoryData>,
    pub(crate) basis: Arc<CostBasis>,
    /// Hours of MRP on each date with extra time.
    capacity: Arc<BTreeMap<ExtKey, BTreeMap<NaiveDate, CapacityDay>>>,
}

impl LongerHours {
    /// Puts the hours into the inputs of MRP. A plan without capacity has no hours.
    pub(crate) fn add_to(&self, inputs: &mut Arc<PlanningInputs>) {
        if inputs.snapshot.capacity.is_none() || self.capacity.is_empty() {
            return;
        }
        let Some(capacity) = &mut Arc::make_mut(inputs).snapshot.capacity else {
            return;
        };
        for (id, days) in self.capacity.iter() {
            if let Some(center) = capacity.work_centers.get_mut(id) {
                center.dates.extend(days);
            }
        }
    }
}

/// The longer calendars of a policy by station.
struct Longer {
    open: BTreeMap<sched_core::ExtKey, Vec<TimeInterval>>,
    added: BTreeMap<sched_core::ExtKey, Vec<TimeInterval>>,
}

/// Returns the extra seconds of a normal week: the middle value of all complete weeks.
///
/// A closed week or a special shift does not change it.
fn weekly_extra_s(added: &[TimeInterval], end_at: SchedTime) -> i64 {
    let mut weeks = BTreeMap::<_, i64>::new();
    for span in added {
        *weeks.entry(span.start_at.0 / WEEK_S).or_default() += span.end_at.0 - span.start_at.0;
    }
    let complete = end_at.0 / WEEK_S;
    let of = |week| weeks.get(&week).copied().unwrap_or(0);
    let mut seconds: Vec<_> = (0..complete.max(1)).map(of).collect();
    seconds.sort_unstable();
    seconds[seconds.len() / 2]
}

fn longer_factory(stored: &FactoryData, longer: &Longer) -> Result<FactoryData, SimError> {
    let mut factory = stored.clone();
    let end_at = factory.clock.end_at();
    let schedule = &mut factory.schedule;
    for resource in &mut schedule.resources {
        let Some(open) = longer.open.get(&resource.id) else {
            continue;
        };
        let calendars = &schedule.calendars;
        let stored = calendars
            .iter()
            .find(|row| row.calendar_id == resource.calendar_id);
        let stored = stored.ok_or_else(|| {
            error::invalid_start(format!("station {} has no calendar", resource.durable_key))
        })?;
        let extra = weekly_extra_s(&longer.added[&resource.id], end_at);
        let weekly = (i64::from(stored.weekly_open_s) + extra).min(WEEK_S);
        // Other stations can have the same stored calendar.
        let calendar = PreExpandedCalendar {
            calendar_id: sched_core::ExtKey(format!("longer {}", resource.id.0)),
            intervals: open.clone(),
            weekly_open_s: u32::try_from(weekly).unwrap_or(stored.weekly_open_s),
        };
        resource.calendar_id = calendar.calendar_id.clone();
        schedule.calendars.push(calendar);
    }
    Ok(factory)
}

impl StartData {
    /// Gives each policy with extra hours its own factory, open hours and hours of MRP.
    ///
    /// Also adds the warnings about extra hours with another effect than the user expects.
    /// Give every work center, because a station can belong to several of them.
    /// `limit_pct` is the usable percent of the open hours of the system.
    ///
    /// # Errors
    ///
    /// Returns invalid start data for a work center that `centers` does not have.
    pub fn add_extra_hours(
        &mut self,
        centers: &BTreeMap<CenterName, CenterFacts>,
        shifts: &ShiftCalendars,
        limit_pct: Decimal,
    ) -> Result<(), SimError> {
        let mut warnings = Vec::new();
        for (index, policy) in self.settings.policies.iter().enumerate() {
            let entries = policy.extra_hours.iter();
            if entries.clone().all(|entry| entry.hours.is_zero()) {
                continue;
            }
            let Some(first) = self.conditions.first() else {
                continue;
            };
            let longer = self.longer(policy, (centers, shifts), &first.factory, &mut warnings)?;
            let basis = Arc::new(self.basis.with_open_time(&longer.open));
            let own = |id: &ExtKey| centers.values().find(|center| center.id == *id)?.limit_pct;
            let limit_of = |id: &ExtKey| {
                let pct = own(id).or(policy.capacity_limit_pct);
                pct.unwrap_or(limit_pct)
            };
            let capacity = capacity(&basis, &longer, limit_of, &first.factory)?;
            let capacity = Arc::new(capacity);
            // Conditions with the same factory share the longer one too.
            let mut factories = BTreeMap::new();
            let offset = self
                .cases
                .partition_point(|start| start.case.policy < index);
            for start in self.cases[offset..]
                .iter_mut()
                .take_while(|start| start.case.policy == index)
            {
                let stored = &self.conditions[start.case.condition].factory;
                let key = Arc::as_ptr(stored);
                let factory = if let Some(factory) = factories.get(&key) {
                    Arc::clone(factory)
                } else {
                    let factory = Arc::new(longer_factory(stored, &longer)?);
                    factories.insert(key, Arc::clone(&factory));
                    factory
                };
                start.longer = Some(LongerHours {
                    factory,
                    basis: Arc::clone(&basis),
                    capacity: Arc::clone(&capacity),
                });
            }
        }
        self.warnings.extend(warnings);
        Ok(())
    }

    /// Calculates the longer calendars of a policy.
    fn longer(
        &self,
        policy: &Policy,
        (centers, shifts): (&BTreeMap<CenterName, CenterFacts>, &ShiftCalendars),
        factory: &FactoryData,
        warnings: &mut Vec<String>,
    ) -> Result<Longer, SimError> {
        let midnights = factory.clock.days().iter();
        let midnights: Vec<_> = midnights.map(|day| day.first_midnight_at).collect();
        let mut wanted = BTreeMap::<_, u32>::new();
        let mut named = Vec::new();
        for entry in &policy.extra_hours {
            let name = (entry.work_center.clone(), entry.site.clone());
            let text = format!("{} at {}", entry.work_center, entry.site);
            let center = centers.get(&name).ok_or_else(|| {
                error::invalid_start(format!("the work center {text} does not exist"))
            })?;
            let mut stations = Vec::new();
            let mut shared = false;
            for (station, count) in self.basis.stations_of(&center.id) {
                let seconds = wanted.entry(station.clone()).or_default();
                // A station of two named work centers gets the longer time.
                *seconds = entry.seconds().max(*seconds);
                stations.push(station.clone());
                shared |= count > 1;
            }
            if shared && !entry.hours.is_zero() {
                warnings.push(format!(
                    "Policy {}: a station of {text} also belongs to another work center, which gets its extra hours too.",
                    policy.name
                ));
            }
            named.push((text, stations));
        }
        let mut longer = Longer {
            open: BTreeMap::new(),
            added: BTreeMap::new(),
        };
        let mut cut = Vec::new();
        let resources = factory.schedule.resources.iter();
        let calendars: BTreeMap<_, _> = resources.map(|row| (&row.id, &row.calendar_id)).collect();
        for (station, seconds) in wanted {
            let open = self.basis.open_of(&station);
            let stored = calendars
                .get(&station)
                .and_then(|id| shifts.by_calendar.get(*id));
            let stored = stored.ok_or_else(|| {
                error::invalid_start(format!("station {} has no stored shifts", station.0))
            })?;
            let end_at = shifts.end_at;
            let more = longer_shifts(open, stored, &midnights, end_at, seconds);
            if more.cut {
                cut.push(station.clone());
            }
            if !more.added.is_empty() {
                longer.open.insert(station.clone(), more.open);
                longer.added.insert(station, more.added);
            }
        }
        for ((text, stations), entry) in named.iter().zip(&policy.extra_hours) {
            if entry.hours.is_zero() {
                continue;
            }
            let problem = if !stations.iter().any(|id| longer.open.contains_key(id)) {
                "change nothing, because its stations have no closed time after a shift or no shift"
            } else if stations.iter().any(|id| cut.contains(id)) {
                "are shorter on some days, because the next shift starts before their end"
            } else {
                continue;
            };
            warnings.push(format!(
                "Policy {}: the extra hours of {text} {problem}.",
                policy.name
            ));
        }
        Ok(longer)
    }
}

/// Returns the hours of MRP on each date with extra time, by the rules of its extraction.
fn capacity(
    basis: &CostBasis,
    longer: &Longer,
    limit_of: impl Fn(&ExtKey) -> Decimal,
    factory: &FactoryData,
) -> Result<BTreeMap<ExtKey, BTreeMap<NaiveDate, CapacityDay>>, SimError> {
    let clock = &factory.clock;
    let mut found = BTreeMap::new();
    for center in basis.work_centers() {
        let stations: Vec<_> = basis.stations_of(&center.id).map(|row| row.0).collect();
        let mut changed = BTreeMap::new();
        for span in stations
            .iter()
            .filter_map(|id| longer.added.get(*id))
            .flatten()
        {
            clock.add_seconds(*span, &mut changed)?;
        }
        if changed.is_empty() {
            continue;
        }
        let mut days = BTreeMap::<_, CapacityDay>::new();
        for station in stations {
            let mut own = BTreeMap::new();
            for span in basis.open_of(station) {
                clock.add_seconds(*span, &mut own)?;
            }
            for (date, seconds) in own {
                if changed.contains_key(&date) {
                    let day = days.entry(date).or_default();
                    day.station_s = day.station_s.max(seconds);
                    day.bucket_s += seconds;
                }
            }
        }
        let limit = limit_of(&center.id);
        for day in days.values_mut() {
            let seconds = Decimal::from(day.bucket_s).checked_mul(limit);
            let seconds = seconds.map(|seconds| (seconds / Decimal::ONE_HUNDRED).floor());
            day.bucket_s = seconds
                .and_then(|seconds| i64::try_from(seconds).ok())
                .ok_or_else(|| error::arithmetic_overflow("the hours of a work center"))?;
        }
        found.insert(center.id.clone(), days);
    }
    Ok(found)
}
