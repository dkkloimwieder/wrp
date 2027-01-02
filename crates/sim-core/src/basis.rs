//! Standard costs, rates and counted days that all trials of a run share.
//!
//! [CostBasis] never changes during the run, so every thread can read it.
//! Values have at most ten decimal places, so their sums are exact. Costs of
//! one unit and rates keep all digits.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use cost_core::{Cost, OperationCost, SourceCost, StandardCosts};
use mrp_core::{ExtKey, ItemSource, NodeKey, PlanningSnapshot, PoolNodeKey, SourceType};
use rust_decimal::{Decimal, RoundingStrategy};
use sched_core::{SchedTime, TimeInterval};

use crate::calendar::SimClock;
use crate::settings::{ItemGroup, RunSettings};
use crate::vendors::VendorBasis;
use crate::world::Purchase;
use crate::{SimError, error};

const VALUE_SCALE: u32 = 10;
const SECONDS_PER_HOUR: Decimal = Decimal::from_parts(3600, 0, 0, false, 0);

fn in_range(value: Option<Decimal>) -> Result<Decimal, SimError> {
    value.ok_or_else(|| error::arithmetic_overflow("cost or value"))
}

/// Adds two costs. Digits after the 28th are rounded.
pub(crate) fn plus(a: Decimal, b: Decimal) -> Result<Decimal, SimError> {
    in_range(a.checked_add(b))
}

/// Subtracts two costs. Digits after the 28th are rounded.
pub(crate) fn minus(a: Decimal, b: Decimal) -> Result<Decimal, SimError> {
    in_range(a.checked_sub(b))
}

/// Multiplies a cost. Digits after the 28th are rounded.
pub(crate) fn times(a: Decimal, b: Decimal) -> Result<Decimal, SimError> {
    in_range(a.checked_mul(b))
}

/// Divides a cost by a number that is not zero. Digits after the 28th are rounded.
pub(crate) fn per(a: Decimal, b: Decimal) -> Result<Decimal, SimError> {
    in_range(a.checked_div(b))
}

/// Rounds a new value half-up to ten places.
pub(crate) fn round_value(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(VALUE_SCALE, RoundingStrategy::MidpointAwayFromZero)
}

/// Converts seconds into decimal hours.
pub(crate) fn hours(seconds: u64) -> Decimal {
    Decimal::from(seconds) / SECONDS_PER_HOUR
}

/// The days of a run whose results count.
///
/// They start at the first midnight of the first counted day and end at
/// midnight after the last one. A job that ends exactly at midnight belongs to
/// the day before, as a shipment does. Goods that arrive exactly at midnight
/// belong to the new day, because the receiving cutoff can be 00:00. So each
/// event counts in only one of two periods that meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    counted_from: SchedTime,
    end_at: SchedTime,
    first_date: NaiveDate,
    end_date: NaiveDate,
    last_date: NaiveDate,
}

impl Period {
    /// Reads the counted days from the settings.
    ///
    /// # Errors
    ///
    /// Returns an error if the clock does not contain the first date after the
    /// run, or if no day counts.
    pub fn new(clock: &SimClock, settings: &RunSettings) -> Result<Self, SimError> {
        let dates = settings.counted_from().zip(settings.end_date());
        let (first_date, end_date) =
            dates.ok_or_else(|| error::outside_clock("the end of the run"))?;
        if end_date <= first_date {
            return Err(error::invalid_clock("the run needs a counted day"));
        }
        Ok(Self {
            // Count only time since the run began.
            counted_from: clock.day(first_date)?.first_midnight_at.max(SchedTime(0)),
            end_at: clock.day(end_date)?.first_midnight_at,
            first_date,
            end_date,
            last_date: settings.last_date().unwrap_or(end_date),
        })
    }

    /// Ends the extra days before this date.
    pub(crate) fn ending(self, last_date: NaiveDate) -> Self {
        Self { last_date, ..self }
    }

    /// Returns the end of the warm-up.
    pub fn counted_from(self) -> SchedTime {
        self.counted_from
    }

    /// Returns the end of the counted days.
    pub fn end_at(self) -> SchedTime {
        self.end_at
    }

    /// Whether a job that ends at this time counts.
    pub(crate) fn contains_end(self, at: SchedTime) -> bool {
        // The first second of the run has no day before it.
        let started = at > self.counted_from || self.counted_from == SchedTime(0);
        started && at <= self.end_at
    }

    /// Whether goods that arrive at this time from a vendor or another site count.
    pub(crate) fn contains_arrival(self, at: SchedTime) -> bool {
        (self.counted_from..self.end_at).contains(&at)
    }

    /// Whether a sale with this need date counts.
    pub(crate) fn contains_date(self, date: NaiveDate) -> bool {
        (self.first_date..self.end_date).contains(&date)
    }

    /// Returns the first counted date.
    pub(crate) fn first_date(self) -> NaiveDate {
        self.first_date
    }

    /// Returns the first date after the counted days.
    pub(crate) fn end_date(self) -> NaiveDate {
        self.end_date
    }

    /// Returns the first date after the last possible extra day.
    pub(crate) fn last_date(self) -> NaiveDate {
        self.last_date
    }

    /// Returns the length of the counted time.
    pub(crate) fn seconds(self) -> u64 {
        self.end_at.0.abs_diff(self.counted_from.0)
    }

    /// Returns the seconds of an interval that count.
    pub(crate) fn counted_s(self, span: TimeInterval) -> u64 {
        let start_at = span.start_at.max(self.counted_from);
        let end_at = span.end_at.min(self.end_at);
        if start_at < end_at {
            end_at.0.abs_diff(start_at.0)
        } else {
            0
        }
    }
}

/// The open time of a station that works for a work center.
///
/// A station of several work centers has one entry for each of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StationCalendar {
    /// Resource identifier.
    pub station: sched_core::ExtKey,
    /// Work center that uses the station.
    pub work_center_id: ExtKey,
    /// Sorted open intervals of the whole run, in seconds of the run.
    pub open: Vec<TimeInterval>,
}

/// An item at a site.
#[derive(Debug, Clone)]
pub(crate) struct Place {
    pub(crate) node: NodeKey,
    /// Unrounded standard cost of the preferred source.
    pub(crate) standard: Decimal,
    pub(crate) group: ItemGroup,
    /// Whether the preferred source of this site is a make source. The group follows a transfer
    /// to its origin instead.
    pub(crate) made: bool,
}

/// Cost of one source and the parts of it that the differences need.
#[derive(Debug, Clone)]
pub(crate) struct SourceBasis {
    /// Unrounded cost of one good unit.
    pub(crate) cost: Decimal,
    /// Absent for purchases and transfers.
    pub(crate) make: Option<MakeBasis>,
}

/// Costs of one started unit and the rates of the route.
#[derive(Debug, Clone)]
pub(crate) struct MakeBasis {
    /// Good units for one started unit.
    pub(crate) yield_rate: Decimal,
    /// Parts including component loss at standard cost.
    pub(crate) parts: Decimal,
    /// Share of the setup in a standard lot.
    pub(crate) setup: Decimal,
    pub(crate) run: Decimal,
    /// One entry for each operation in route order.
    pub(crate) operations: Vec<OperationRates>,
}

#[derive(Debug, Clone)]
pub(crate) struct OperationRates {
    /// Position in [CostBasis::work_centers].
    pub(crate) work_center: usize,
    pub(crate) labor: Decimal,
    pub(crate) overhead: Decimal,
    /// Setup cost of one unit in a standard lot.
    pub(crate) unit_setup: Decimal,
    /// Run cost of one unit at the rate.
    pub(crate) unit_run: Decimal,
}

impl MakeBasis {
    fn new(
        source: &ItemSource,
        costed: &SourceCost,
        work_centers: &WorkCenters,
    ) -> Result<Self, SimError> {
        let mut make = Self {
            yield_rate: per(source.item_yield(), Decimal::ONE_HUNDRED)?,
            parts: Decimal::ZERO,
            setup: Decimal::ZERO,
            run: Decimal::ZERO,
            operations: Vec::with_capacity(costed.operations.len()),
        };
        for part in &costed.parts {
            make.parts = plus(make.parts, times(part.quantity, total(part.cost)?)?)?;
        }
        for operation in &costed.operations {
            let OperationCost {
                setup_s,
                run_rate,
                standard_lot_qty,
                labor_rate,
                overhead_rate,
                ..
            } = *operation;
            let rate = plus(labor_rate, overhead_rate)?;
            // Without a standard lot there is no setup.
            let unit_setup = match standard_lot_qty {
                Some(lot) => per(times(setup_s, rate)?, times(lot, SECONDS_PER_HOUR)?)?,
                None => Decimal::ZERO,
            };
            let unit_run = per(rate, run_rate)?;
            make.setup = plus(make.setup, unit_setup)?;
            make.run = plus(make.run, times(unit_run, operation.input_rate)?)?;
            make.operations.push(OperationRates {
                work_center: work_centers.position(&operation.work_center_id),
                labor: labor_rate,
                overhead: overhead_rate,
                unit_setup,
                unit_run,
            });
        }
        Ok(make)
    }
}

impl OperationRates {
    /// Returns the labor and the overhead of some seconds as new values.
    pub(crate) fn value(&self, seconds: u64) -> Result<(Decimal, Decimal), SimError> {
        let value = |rate| per(times(rate, seconds.into())?, SECONDS_PER_HOUR).map(round_value);
        Ok((value(self.labor)?, value(self.overhead)?))
    }
}

/// Numbers of the work centers in the order of their identifiers.
struct WorkCenters(BTreeMap<ExtKey, usize>);

impl WorkCenters {
    fn new<'a>(ids: impl Iterator<Item = &'a ExtKey>) -> Self {
        let ids: BTreeSet<_> = ids.collect();
        Self(ids.into_iter().cloned().zip(0..).collect())
    }

    fn position(&self, id: &ExtKey) -> usize {
        self.0[id]
    }
}

/// A work center and its open time.
#[derive(Debug, Clone)]
pub(crate) struct WorkCenter {
    pub(crate) id: ExtKey,
    /// Open seconds of its stations in the counted days.
    pub(crate) open_s: u64,
    /// Open intervals of its stations in the whole run, one station after the other.
    pub(crate) open: Vec<TimeInterval>,
}

/// Standard costs, rates and open hours of one run.
#[derive(Debug, Clone)]
pub struct CostBasis {
    period: Period,
    places: Vec<Place>,
    // Item, then site, so a lookup copies no key.
    positions: BTreeMap<ExtKey, BTreeMap<ExtKey, usize>>,
    sources: BTreeMap<ExtKey, SourceBasis>,
    unit_costs: BTreeMap<ExtKey, Decimal>,
    vendors: VendorBasis,
    work_centers: Vec<WorkCenter>,
    stations: BTreeMap<sched_core::ExtKey, Station>,
}

/// The work centers of a station by their positions, and its open intervals.
#[derive(Debug, Clone, Default)]
struct Station {
    centers: Vec<usize>,
    open: Vec<TimeInterval>,
}

fn total(cost: Cost) -> Result<Decimal, SimError> {
    in_range(cost.total())
}

fn text(item: &ExtKey, site: &ExtKey) -> String {
    format!("item {} at site {}", item.0, site.0)
}

/// Sources of a snapshot by their keys.
struct Sources<'a>(BTreeMap<&'a ExtKey, &'a ItemSource>);

impl<'a> Sources<'a> {
    fn new(snapshot: &'a PlanningSnapshot) -> Self {
        Self(snapshot.sources.iter().map(|s| (&s.id, s)).collect())
    }

    fn source(&self, id: &ExtKey) -> Result<&'a ItemSource, SimError> {
        let source = self.0.get(id).copied();
        source.ok_or_else(|| error::invalid_start(format!("no source {} for its cost", id.0)))
    }
}

/// Returns the group of each item at a site that has a standard cost.
///
/// The group follows the preferred source through transfers to its origin. A made
/// item is an assembly if any make source of any site uses it, otherwise it is a
/// finished item. The stock values and the item settings use this one rule.
///
/// # Errors
///
/// Returns invalid start data if the costs name a source that the snapshot does not have.
pub(crate) fn groups(
    snapshot: &PlanningSnapshot,
    costs: &StandardCosts,
) -> Result<BTreeMap<NodeKey, ItemGroup>, SimError> {
    let known = Sources::new(snapshot);
    let revisions: BTreeSet<_> = known
        .0
        .iter()
        .filter(|(id, s)| s.source_type == SourceType::Make && costs.by_source.contains_key(**id))
        .filter_map(|(_, s)| s.bom_revision_id.as_ref())
        .collect();
    let used: BTreeSet<_> = snapshot
        .boms
        .iter()
        .filter(|bom| revisions.contains(&bom.id))
        .flat_map(|bom| &bom.components)
        .map(|line| &line.component_item_id)
        .collect();
    let mut groups = BTreeMap::new();
    for (node, id) in &costs.preferred {
        let mut origin = known.source(id)?;
        // The costs exist, so the transfers have no cycle.
        while origin.source_type == SourceType::Transfer {
            let next = origin.src_site_location_id.as_ref().and_then(|site| {
                costs.preferred.get(&NodeKey {
                    item_id: node.item_id.clone(),
                    site_location_id: site.clone(),
                })
            });
            origin = known.source(next.ok_or_else(|| {
                let item = text(&node.item_id, &node.site_location_id);
                error::invalid_start(format!("the transfer of {item} has no origin"))
            })?)?;
        }
        let group = match origin.source_type {
            SourceType::Make if used.contains(&node.item_id) => ItemGroup::Assembly,
            SourceType::Make => ItemGroup::Finished,
            SourceType::Buy | SourceType::Transfer => ItemGroup::Purchased,
        };
        groups.insert(node.clone(), group);
    }
    Ok(groups)
}

impl CostBasis {
    /// Prepares the costs of a run.
    ///
    /// Give the snapshot and the answer of [cost_core::standard_costs], and
    /// the purchase cost of one unit by item. If no source is valid on the first
    /// day, the first later source sets the standard cost.
    ///
    /// # Errors
    ///
    /// Returns invalid start data if the costs name a source that the snapshot
    /// does not have. Also fails if a cost is out of range.
    pub fn new(
        snapshot: &PlanningSnapshot,
        unit_costs: &BTreeMap<ExtKey, Decimal>,
        costs: &StandardCosts,
        stations: &[StationCalendar],
        period: Period,
    ) -> Result<Self, SimError> {
        let known = Sources::new(snapshot);
        let groups = groups(snapshot, costs)?;
        let mut places = Vec::with_capacity(groups.len());
        let mut positions = BTreeMap::<_, BTreeMap<_, _>>::new();
        for (node, group) in groups {
            positions
                .entry(node.item_id.clone())
                .or_default()
                .insert(node.site_location_id.clone(), places.len());
            places.push(Place {
                made: known.source(&costs.preferred[&node])?.source_type == SourceType::Make,
                standard: in_range(costs.standard(&node).and_then(Cost::total))?,
                node,
                group,
            });
        }

        let operations = costs.by_source.values().flat_map(|cost| &cost.operations);
        let centers = WorkCenters::new(
            operations
                .map(|o| &o.work_center_id)
                .chain(stations.iter().map(|s| &s.work_center_id)),
        );
        let mut sources = BTreeMap::new();
        for (id, costed) in &costs.by_source {
            let source = known.source(id)?;
            let make = (source.source_type == SourceType::Make)
                .then(|| MakeBasis::new(source, costed, &centers))
                .transpose()?;
            let cost = total(costed.cost)?;
            sources.insert(id.clone(), SourceBasis { cost, make });
        }

        let bought = snapshot.sources.iter();
        let bought = bought.filter(|source| source.source_type == SourceType::Buy);
        let vendors = VendorBasis::new(
            places
                .iter()
                .map(|place| (&place.node, place.group, &costs.preferred[&place.node])),
            bought.filter_map(|source| Some((source, sources.get(&source.id)?.cost))),
        );

        let mut open = vec![Vec::new(); centers.0.len()];
        let mut own = BTreeMap::<_, Station>::new();
        for row in stations {
            let center = centers.position(&row.work_center_id);
            open[center].extend_from_slice(&row.open);
            let station = own.entry(row.station.clone()).or_default();
            station.centers.push(center);
            station.open.clone_from(&row.open);
        }
        Ok(Self {
            period,
            places,
            positions,
            sources,
            unit_costs: unit_costs.clone(),
            vendors,
            work_centers: centers
                .0
                .into_keys()
                .zip(open)
                .map(|(id, open)| WorkCenter {
                    id,
                    open_s: open.iter().map(|span| period.counted_s(*span)).sum(),
                    open,
                })
                .collect(),
            stations: own,
        })
    }

    /// Returns the same costs with another open time of some stations.
    pub(crate) fn with_open_time(
        &self,
        changed: &BTreeMap<sched_core::ExtKey, Vec<TimeInterval>>,
    ) -> Self {
        let mut basis = self.clone();
        for (id, open) in changed {
            if let Some(station) = basis.stations.get_mut(id) {
                station.open.clone_from(open);
            }
        }
        for center in &mut basis.work_centers {
            center.open.clear();
        }
        for station in basis.stations.values() {
            for center in &station.centers {
                let center = &mut basis.work_centers[*center];
                center.open.extend_from_slice(&station.open);
            }
        }
        for center in &mut basis.work_centers {
            let counted = center.open.iter().map(|span| self.period.counted_s(*span));
            center.open_s = counted.sum();
        }
        basis
    }

    /// Returns the days that count.
    pub fn period(&self) -> Period {
        self.period
    }

    /// Returns the historical item type at each costed site, following transfers.
    pub fn item_types(&self) -> impl Iterator<Item = (&NodeKey, ItemGroup)> {
        self.places.iter().map(|p| (&p.node, p.group))
    }

    pub(crate) fn places(&self) -> &[Place] {
        &self.places
    }

    /// Returns the position of an item at a site in [Self::places].
    pub(crate) fn position(&self, node: &PoolNodeKey) -> Result<usize, SimError> {
        self.costed_position(node).ok_or_else(|| {
            let item = text(&node.item_id, &node.site_location_id);
            error::invalid_start(format!("{item} has no estimated cost"))
        })
    }

    /// Returns no position for a sales item without an estimated cost.
    pub(crate) fn costed_position(&self, node: &PoolNodeKey) -> Option<usize> {
        self.positions
            .get(&node.item_id)?
            .get(&node.site_location_id)
            .copied()
    }

    pub(crate) fn source(&self, id: &ExtKey) -> Result<&SourceBasis, SimError> {
        self.sources
            .get(id)
            .ok_or_else(|| error::invalid_plan(format!("source {} has no estimated cost", id.0)))
    }

    /// Returns the cost and the route of a make source.
    pub(crate) fn make(&self, id: &ExtKey) -> Result<(&SourceBasis, &MakeBasis), SimError> {
        let source = self.source(id)?;
        let make = source.make.as_ref();
        make.map(|make| (source, make))
            .ok_or_else(|| error::invalid_plan(format!("a job uses source {}", id.0)))
    }

    /// Returns the value of an opening stock at standard cost.
    ///
    /// # Errors
    ///
    /// Returns an error for an item without a standard cost and for a value that is too large.
    pub fn stock_value(&self, stock: &[(PoolNodeKey, Decimal)]) -> Result<Decimal, SimError> {
        // The ledger adds up the pools of an item before it rounds.
        let mut places = BTreeMap::<usize, Decimal>::new();
        for (node, units) in stock {
            let sum = places.entry(self.position(node)?).or_default();
            *sum = plus(*sum, *units)?;
        }
        places
            .into_iter()
            .try_fold(Decimal::ZERO, |value, (place, units)| {
                plus(
                    value,
                    round_value(times(self.places[place].standard, units)?),
                )
            })
    }

    /// Returns the value of some units at standard cost.
    pub(crate) fn value_at_standard(
        &self,
        node: &PoolNodeKey,
        units: Decimal,
    ) -> Result<Decimal, SimError> {
        let place = &self.places[self.position(node)?];
        Ok(round_value(times(place.standard, units)?))
    }

    /// Returns the cost of one unit of a purchase.
    ///
    /// This is the price of its source. A purchase without a known source has the unit cost
    /// of the item, or else the standard cost of the item at the site.
    pub(crate) fn price(&self, purchase: &Purchase) -> Result<Decimal, SimError> {
        let source = purchase.item_source_id.as_ref();
        if let Some(source) = source.and_then(|id| self.sources.get(id)) {
            return Ok(source.cost);
        }
        let node = &purchase.node;
        match self.unit_costs.get(&node.item_id) {
            Some(cost) => Ok(*cost),
            None => Ok(self.places[self.position(node)?].standard),
        }
    }

    pub(crate) fn vendors(&self) -> &VendorBasis {
        &self.vendors
    }

    /// Returns the centers whose hours the run records.
    pub fn center_ids(&self) -> impl Iterator<Item = &ExtKey> {
        self.work_centers.iter().map(|c| &c.id)
    }

    pub(crate) fn work_centers(&self) -> &[WorkCenter] {
        &self.work_centers
    }

    /// Returns the work center of an operation of a make source.
    pub(crate) fn work_center_of(&self, source: &ExtKey, operation: usize) -> Option<&ExtKey> {
        let make = self.sources.get(source)?.make.as_ref()?;
        let rates = make.operations.get(operation)?;
        Some(&self.work_centers[rates.work_center].id)
    }

    /// Returns the position of the work center of an operation of a make source.
    pub(crate) fn center_position(&self, source: &ExtKey, operation: usize) -> Option<usize> {
        let make = self.sources.get(source)?.make.as_ref()?;
        make.operations.get(operation).map(|row| row.work_center)
    }

    /// Returns the cost of one hour of an operation, zero for an unknown one.
    pub(crate) fn rate_of(&self, source: &ExtKey, operation: usize) -> Decimal {
        let make = self.sources.get(source).and_then(|row| row.make.as_ref());
        let rates = make.and_then(|make| make.operations.get(operation));
        rates.map_or(Decimal::ZERO, |rates| rates.labor + rates.overhead)
    }

    /// Returns every station.
    pub(crate) fn stations(&self) -> impl Iterator<Item = &sched_core::ExtKey> {
        self.stations.keys()
    }

    /// Returns the sorted open intervals of a station.
    pub(crate) fn open_of(&self, station: &sched_core::ExtKey) -> &[TimeInterval] {
        self.stations.get(station).map_or(&[], |row| &row.open)
    }

    /// Returns the stations of a work center, each with the number of its work centers.
    pub(crate) fn stations_of(
        &self,
        center: &ExtKey,
    ) -> impl Iterator<Item = (&sched_core::ExtKey, usize)> {
        let position = self.work_centers.iter().position(|row| row.id == *center);
        let stations = self.stations.iter();
        let stations =
            stations.filter(move |row| position.is_some_and(|at| row.1.centers.contains(&at)));
        stations.map(|(id, station)| (id, station.centers.len()))
    }

    /// Returns the positions of the work centers that use a station.
    pub(crate) fn centers_of(&self, station: &sched_core::ExtKey) -> &[usize] {
        self.stations.get(station).map_or(&[], |row| &row.centers)
    }

    /// Returns the counted seconds of an interval in which a station is open.
    pub(crate) fn open_s(&self, station: &sched_core::ExtKey, span: TimeInterval) -> u64 {
        let open = self.stations.get(station).into_iter();
        open.flat_map(|row| &row.open)
            .map(|open| {
                self.period.counted_s(TimeInterval {
                    start_at: open.start_at.max(span.start_at),
                    end_at: open.end_at.min(span.end_at),
                })
            })
            .sum()
    }
}
