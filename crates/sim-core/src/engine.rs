//! The main loop: events of the factory from the first plan to the end of the trial.
//!
//! [simulate] keeps the time and decides what happens at each second. The
//! [World] moves the units, a [Planner] makes the plans and an [Observer]
//! counts values and hours.
//!
//! Events at one second have a fixed order:
//!
//! 1. Operations and repairs end, then stations stop.
//! 2. Goods arrive, then goods leave processing.
//! 3. Late orders get a new promise.
//! 4. The planner makes a new plan. The schedule sets the start dates for work releases. On some days there is only a schedule.
//! 5. Purchases are placed.
//! 6. Transfers leave.
//! 7. Sales ship.
//! 8. Operations start.
//!
//! Steps 3 to 5 happen once. The others repeat until nothing changes,
//! because work of zero length and transfers without transit days end in the
//! second in which they start.
//!
//! After the counted days the factory works on until every counted sale is
//! shipped. The [Observer] does not see these extra days.

mod late;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use mrp_core::qty;
use mrp_core::{ExtKey, NodeKey, PlannedOrderId, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::{
    EdgeLag, SchedOperation, SchedTime, SiteWorkingDay, StaticSchedule, TimeInterval,
    TransferRoute, Trip, add_local_days, first_open, material::MaterialScope, ready_after, run_s,
};

use crate::assign::NewPlan;
use crate::calendar::SimClock;
use crate::events::{
    self, ChangeRange, EventError, LateOrders, MeanHours, OrderKey, Percent, PercentRange, Range,
    StationStops, TransferKey, VendorDelay, VendorOutages,
};
use crate::ids::{JobId, NeedKey, PurchaseId, SaleId, SupplyKey, TransferId, WorkRef};
use crate::item_check::OrderBook;
use crate::late_days::LateLine;
use crate::random::Trial;
use crate::release::ReleaseRule;
use crate::settings::{
    self, EventKey, Events, LateVariant, OutageVariant, SettingFault, StopVariant,
};
use crate::shop::{job_route, lag_s};
use crate::stations::{Schedule, ScheduledDispatch, StationStopList, begin, begin_random, resume};
use crate::vendors::VendorData;
use crate::waits::{
    Goods, OpenWait, OperationRecord, PurchaseRecord, TransferRecord, WaitReason, Waiting, Waits,
    missing_part,
};
use crate::world::{
    Job, LossEffects, OpenSale, OperationRun, OperationStatus, PartNeeds, ProcessingLot, Purchase,
    QueuedOperation, Sale, Transfer, World, largest_units,
};
use crate::{SimError, error};

/// Units of a part for one started unit of its product, not rounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartUse {
    /// BOM quantities and part rates along the path of the part, multiplied.
    pub numerator: Decimal,
    /// Rates of the stock units along the path, multiplied.
    pub denominator: Decimal,
    /// Product of the component yields along this path as a fraction.
    pub yield_factor: Decimal,
}

impl PartUse {
    /// Returns the need that MRP plans for some started units, rounded once as in MRP.
    ///
    /// A need never comes from the rounded need of more units, because it would round twice.
    /// More units never need fewer parts.
    ///
    /// # Errors
    ///
    /// Returns an error if a value is out of range or if lost digits could change the result.
    pub fn need(&self, units: Decimal, whole: bool) -> Result<Decimal, SimError> {
        if self.numerator.is_zero() {
            return Ok(Decimal::ZERO);
        }
        Ok(qty::part_need(
            units,
            self.numerator,
            self.denominator,
            self.yield_factor,
            whole,
        )?)
    }
}

/// Makes the plans of one policy.
pub trait Planner {
    /// Plans from the state of the factory at a local midnight.
    ///
    /// The answer has the new orders and who gets their units. The planner must
    /// know only what a planner knows: the promised dates, not the real arrivals.
    ///
    /// After a random delay, the known arrival of an order or the end of
    /// running work can be at [SimClock::end_at] or later. The planner must
    /// then use a date after its horizon. An error would end the trial.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn plan(&mut self, date: NaiveDate, now: SchedTime, world: &World)
    -> Result<NewPlan, SimError>;

    /// Places the work of the factory at a local midnight.
    ///
    /// The call follows each plan, after the factory took it. It also comes alone on
    /// the days with only a schedule. The orders are then those of the last plan. The
    /// same limits as in [Self::plan] apply to the known times.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError>;

    /// Whether a schedule of this date knows a sale. An unknown sale takes free units when it is due.
    fn knows_sale(&self, _sale: &OpenSale, _date: NaiveDate) -> bool {
        true
    }

    /// Returns the last day on which a plan of this date shows every order.
    ///
    /// Absent if later sales are unknown to it. Then each item ends at another day, and the
    /// plan shows it only up to its last order.
    fn shows_until(&self, _date: NaiveDate) -> Option<NaiveDate> {
        Some(NaiveDate::MAX)
    }

    /// Percentage surviving this operation in the factory.
    fn operation_yield(&self, source: &ExtKey, operation: usize) -> Decimal;

    /// Returns the units of a part for one started unit of a make source.
    ///
    /// The engine copies the factors for each path when it creates the job.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError>;
}

/// Sees every event of the factory and gives the goods their values.
///
/// Each method is one event. It must call the method of [World] with the
/// same name. The defaults do this with a value of zero.
#[expect(
    unused_variables,
    reason = "the names of the arguments explain the empty defaults"
)]
pub trait Observer {
    /// Opens a new second. This is the first call at each time and at the end of the counted days.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn advance(&mut self, now: SchedTime) -> Result<(), SimError> {
        Ok(())
    }

    /// Looks at the factory at the end of the counted days. This is the last call.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn close(&mut self, world: &World) -> Result<(), SimError> {
        Ok(())
    }

    /// Records a comparison for one visible pool and receipt date on the plan date.
    fn plan_change(
        &mut self,
        date: NaiveDate,
        node: &PoolNodeKey,
        changed: Decimal,
        planned: Decimal,
    ) {
    }

    /// Looks at the factory directly after it took a new plan, before the schedule.
    fn planned(&mut self, world: &World) {}

    /// Changes the sales of a test plant before a plan.
    #[cfg(feature = "test-util")]
    fn change_sales(&mut self, _date: NaiveDate, _world: &mut World) -> bool {
        false
    }

    /// Looks at the factory directly after it got a schedule, with or without a new plan.
    fn scheduled(&mut self, world: &World) {}

    /// Checks the state after each pass. Only debug builds call it.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn check(&self, world: &World) -> Result<(), SimError> {
        Ok(())
    }

    /// Places a planned purchase on this date.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn place_purchase(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
        issue_date: NaiveDate,
    ) -> Result<PurchaseId, SimError> {
        Ok(world.place_purchase(lot, issue_date))
    }

    /// Receives a purchase.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn receive_purchase(
        &mut self,
        world: &mut World,
        id: PurchaseId,
        usable_at: SchedTime,
    ) -> Result<Purchase, SimError> {
        world.receive_purchase(id, usable_at, Decimal::ZERO)
    }

    /// Orders a planned transfer. Its goods stay at the origin.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn order_transfer(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
    ) -> Result<TransferId, SimError> {
        Ok(world.order_transfer(lot))
    }

    /// Sends an ordered transfer.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn dispatch(&mut self, world: &mut World, id: TransferId, trip: Trip) -> Result<(), SimError> {
        world.dispatch(id, trip, no_value)
    }

    /// Receives a transfer.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn receive_transfer(
        &mut self,
        world: &mut World,
        id: TransferId,
        usable_at: SchedTime,
    ) -> Result<Transfer, SimError> {
        world.receive_transfer(id, usable_at)
    }

    /// Makes goods in processing usable.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn release(&mut self, world: &mut World, supply: SupplyKey) -> Result<ProcessingLot, SimError> {
        world.release(supply)
    }

    /// Turns a planned lot into a job.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn create_job(&mut self, world: &mut World, lot: PlannedOrderId) -> Result<JobId, SimError> {
        Ok(world.create_job(lot))
    }

    /// Takes the parts of an operation out of the stock.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn take_parts(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
        scope: MaterialScope,
    ) -> Result<Vec<usize>, SimError> {
        world.take_parts(job, operation, scope, no_value)
    }

    /// Starts an operation. A stop can still move its end.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn start_operation(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
        run: OperationRun,
    ) -> Result<(), SimError> {
        world.start_operation(job, operation, run);
        Ok(())
    }

    /// Ends an operation.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn end_operation(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
    ) -> Result<(), SimError> {
        world.end_operation(job, operation);
        Ok(())
    }

    /// Sees units that a job lost. The job already has fewer units, and it is still open.
    ///
    /// The operations and the parts of the job show what these units cost until now.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn scrapped(&mut self, world: &World, job: JobId, quantity: Decimal) -> Result<(), SimError> {
        Ok(())
    }

    /// Sees a work order or a transfer whose order quantity fell for the first time.
    ///
    /// The order can be closed or canceled afterward.
    fn reduced(&mut self, order: SupplyKey) {}

    /// Closes a job. Without good units its cost is a loss.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn finish_job(
        &mut self,
        world: &mut World,
        job: JobId,
        good: Decimal,
        usable_at: SchedTime,
    ) -> Result<Job, SimError> {
        world.finish_job(job, good, usable_at, Decimal::ZERO)
    }

    /// Ships a sale and returns its value. The time is the one of the last [Self::advance].
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn ship(
        &mut self,
        world: &mut World,
        sale: SaleId,
        at: SchedTime,
    ) -> Result<Decimal, SimError> {
        world.ship(sale, at, no_value)
    }

    /// Stops a station until the end of its repair. An operation on it can wait there.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn stop_station(
        &mut self,
        world: &mut World,
        station: &sched_core::ExtKey,
        until: SchedTime,
    ) -> Result<(), SimError> {
        world.set_down(station, Some(until));
        Ok(())
    }
}

fn no_value(_: &PoolNodeKey, _: Decimal) -> Result<Decimal, SimError> {
    Ok(Decimal::ZERO)
}

/// An observer that keeps every default, so all goods have a value of zero.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoObserver;

impl Observer for NoObserver {}

/// Data of the factory that no plan and no event changes. All trials can share it.
#[derive(Debug, Clone, Copy)]
pub struct Factory<'a> {
    /// Dates of the run. They end after the horizon of the last plan, and after
    /// the last extra day with the longest transit and goods processing.
    /// Random delays can go past them.
    pub clock: &'a SimClock,
    /// Calendars, stations and routes in seconds of the run.
    pub schedule: &'a StaticSchedule,
    /// Working days of goods processing by item and site. Absent means none.
    pub processing_days: &'a BTreeMap<NodeKey, u32>,
    /// Business keys for the random events.
    pub names: &'a Names,
    /// Items whose quantities are whole numbers of base units.
    pub whole_items: &'a BTreeSet<ExtKey>,
    /// Items that a site makes, also through a transfer. The use of the others is random.
    pub made_items: &'a BTreeSet<NodeKey>,
}

/// Business keys of items and sites, which give every policy the same random events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Names {
    /// Durable key of each item, for example its number.
    pub items: BTreeMap<ExtKey, String>,
    /// Durable key of each site.
    pub sites: BTreeMap<ExtKey, String>,
}

/// What one trial of one policy does.
#[derive(Debug, Clone, Copy)]
pub struct TrialPlan<'a> {
    /// Parts that a job needs before it starts.
    pub scope: MaterialScope,
    /// Which planned orders become real at a plan.
    pub release: &'a ReleaseRule,
    /// Dates of the plans in ascending order, also those of the extra days.
    pub replan_dates: &'a [NaiveDate],
    /// Dates of the schedules in ascending order, also those of the extra days.
    ///
    /// Each plan makes a schedule too, so its date can be here or not. No date can be
    /// before the first plan.
    pub schedule_dates: &'a [NaiveDate],
    /// First counted date. The trial waits for the sales with a need date from here on.
    pub counted_from: NaiveDate,
    /// First date after the counted days.
    pub end_date: NaiveDate,
    /// First date after the last possible extra day. Without extra days it is the end date.
    pub last_date: NaiveDate,
    /// Random events. Absent means none.
    pub events: Option<&'a RandomEvents>,
    /// Whether released orders run with fewer units if units below them are lost.
    ///
    /// Otherwise they keep their quantity and wait until the units are made again.
    pub short_production: bool,
}

/// The random events of one trial with checked settings.
///
/// An absent event never happens. It is not the same as a change of zero,
/// because the planned number of parts contains the scrap allowance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RandomEvents {
    trial: Trial,
    stops: Option<StationStops>,
    setup: Option<ChangeRange>,
    run: Option<ChangeRange>,
    purchases: Option<LateOrders>,
    transfers: Option<LateOrders>,
    parts: Option<ChangeRange>,
    scrap: Option<PercentRange>,
    vendor_performance: bool,
    outages: Option<VendorOutages>,
    vendors: Arc<VendorData>,
    // Replaces the random scrap.
    #[cfg(feature = "test-util")]
    losses: Option<Vec<Loss>>,
    /// Halve the run time of the first job of this item in a test.
    #[cfg(feature = "test-util")]
    pub early_job: Option<String>,
    /// Delay the first purchase of this item in a test.
    #[cfg(feature = "test-util")]
    pub late_purchase: Option<(String, u32)>,
    /// One station failure at a fixed time in a test without random stops.
    #[cfg(feature = "test-util")]
    pub station_failure: Option<(sched_core::ExtKey, TimeInterval)>,
}

/// Units that a test loses at the end of one operation of one job.
#[cfg(feature = "test-util")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loss {
    /// Durable key of the item.
    pub item: String,
    /// Durable key of the site.
    pub site: String,
    /// Place of the job among the real jobs of this item and site, from one.
    pub job: u32,
    /// Position of the operation in the route, from zero.
    pub operation: usize,
    /// Units that are lost.
    pub units: Decimal,
}

impl RandomEvents {
    /// Checks the settings of the events for one trial.
    ///
    /// # Errors
    ///
    /// Returns invalid settings for a value that [crate::settings::RunSettings::validate] refuses.
    pub fn new(trial: Trial, events: &Events) -> Result<Self, SimError> {
        // The path names the event, because the condition chose the variant.
        let wrong = |event: EventKey| {
            move |error: EventError| fault(&format!("event_variants.{}", event.key()), &error)
        };
        let change = |event, row: Option<settings::Range>| {
            row.map(|row| {
                ChangeRange::new(row.low, row.high, row.distribution).map_err(wrong(event))
            })
            .transpose()
        };
        let late = |event, row: Option<LateVariant>| {
            let read = |row: LateVariant| {
                Ok(LateOrders {
                    percent: Percent::new(row.percent)?,
                    days: Range::new(row.days.low, row.days.high, row.days.distribution)?,
                })
            };
            row.map(|row| read(row).map_err(wrong(event))).transpose()
        };
        let stops = |row: StopVariant| {
            Ok(StationStops {
                mean_open: MeanHours::new(row.mean_open_hours)?,
                repair: {
                    let settings::Range {
                        low,
                        high,
                        distribution,
                    } = row.repair_hours;
                    Range::new(low, high, distribution)?
                },
            })
        };
        let stops = events
            .station_stops
            .map(|row| stops(row).map_err(wrong(EventKey::StationStops)));
        let outages = |row: OutageVariant| {
            let settings::Range {
                low,
                high,
                distribution,
            } = row.days;
            Ok(VendorOutages {
                mean_days: row.mean_days_between.try_into()?,
                days: Range::new(low, high, distribution)?,
            })
        };
        let outages = events
            .vendor_outages
            .map(|row| outages(row).map_err(wrong(EventKey::VendorOutages)));
        let scrap = events.assembly_scrap_pct.map(|row| {
            PercentRange::new(row.low, row.high, row.distribution)
                .map_err(wrong(EventKey::AssemblyScrapPct))
        });
        Ok(Self {
            trial,
            stops: stops.transpose()?,
            setup: change(EventKey::SetupTimePct, events.setup_time_pct)?,
            run: change(EventKey::RunTimePct, events.run_time_pct)?,
            purchases: late(EventKey::LatePurchases, events.late_purchases)?,
            transfers: late(EventKey::LateTransfers, events.late_transfers)?,
            parts: change(EventKey::PartUsePct, events.part_use_pct)?,
            scrap: scrap.transpose()?,
            vendor_performance: events.vendor_performance,
            outages: outages.transpose()?,
            vendors: Arc::default(),
            #[cfg(feature = "test-util")]
            losses: None,
            #[cfg(feature = "test-util")]
            early_job: None,
            #[cfg(feature = "test-util")]
            late_purchase: None,
            #[cfg(feature = "test-util")]
            station_failure: None,
        })
    }

    /// Adds the numbers and the reliability of the vendors.
    ///
    /// Without them, no vendor has own values, and each uses its ID for its outages.
    #[must_use]
    pub fn with_vendors(mut self, vendors: &Arc<VendorData>) -> Self {
        self.vendors = Arc::clone(vendors);
        self
    }

    // Days from the promised date to the arrival without an outage.
    fn purchase_days_late(&self, key: OrderKey<'_>, purchase: &Purchase) -> Result<u32, SimError> {
        #[cfg(feature = "test-util")]
        if let Some((item, days)) = &self.late_purchase
            && key.number == 1
            && key.item == item
        {
            return Ok(*days);
        }
        let (source, vendor) = (&purchase.item_source_id, &purchase.vendor_id);
        let own = self.vendors.reliability(source.as_ref(), vendor.as_ref());
        if let Some(own) = own.filter(|_| self.vendor_performance) {
            let delay = VendorDelay::new(own).map_err(|error| {
                error::invalid_start(format!("reliability of a vendor: {error}"))
            })?;
            return Ok(events::vendor_days_late(self.trial, key, delay));
        }
        let late = self.purchases;
        Ok(late.map_or(0, |late| events::purchase_days_late(self.trial, key, late)))
    }

    // The first day from `arrival` on that is in no outage of the vendor.
    fn after_outage(
        &self,
        start_date: NaiveDate,
        vendor: Option<&ExtKey>,
        arrival: NaiveDate,
    ) -> Option<NaiveDate> {
        let Some((outages, vendor)) = self.outages.zip(vendor) else {
            return Some(arrival);
        };
        let number = self.vendors.numbers.get(vendor).unwrap_or(&vendor.0);
        // The first day after the last outage.
        let mut free = start_date;
        for count in 1.. {
            let outage = events::vendor_outage(self.trial, number, count, outages);
            let first = free.checked_add_days(Days::new(outage.gap_days.into()))?;
            if arrival < first {
                return Some(arrival);
            }
            free = first.checked_add_days(Days::new(outage.days.into()))?;
            if arrival < free {
                return Some(free);
            }
        }
        None
    }

    /// Turns the scrap on and loses exactly these units in place of the random ones.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn with_losses(mut self, losses: Vec<Loss>) -> Self {
        self.losses = Some(losses);
        self
    }

    fn has_scrap(&self) -> bool {
        #[cfg(feature = "test-util")]
        if self.losses.is_some() {
            return true;
        }
        self.scrap.is_some()
    }

    // Units that a job loses at the end of one operation.
    fn scrapped_at(
        &self,
        key: OrderKey<'_>,
        job: &Job,
        operation: usize,
    ) -> Result<Decimal, SimError> {
        #[cfg(feature = "test-util")]
        if let Some(losses) = &self.losses {
            let same = |row: &&Loss| {
                (row.item.as_str(), row.site.as_str(), row.job, row.operation)
                    == (key.item, key.site, key.number, operation)
            };
            return Ok(losses.iter().filter(same).map(|row| row.units).sum());
        }
        let Some(range) = self.scrap else {
            return Ok(Decimal::ZERO);
        };
        let count = u32::try_from(job.operations.len()).ok();
        let ends = u32::try_from(operation).ok().zip(count);
        let units = ends.and_then(|(before, count)| {
            let until = |operation| {
                let started = job.start_qty;
                events::scrap_until(self.trial, key, started, range, operation, count)
            };
            until(before + 1)?.checked_sub(if before == 0 {
                Decimal::ZERO
            } else {
                until(before)?
            })
        });
        units.ok_or_else(|| error::arithmetic_overflow("number of scrapped units"))
    }
}

fn fault(path: &str, error: &EventError) -> SimError {
    error::invalid_settings(vec![SettingFault::new(path, format!("is wrong: {error}"))])
}

/// Runs the factory from the first plan to the end and returns its last state.
///
/// The last counted second is the midnight after the counted days. Work ends, goods
/// arrive and sales ship at that second, but nothing starts. Then the observer closes.
///
/// If a counted sale is still open, the factory works on with its plans and events. It
/// stops as soon as all of them are shipped, or at the last possible midnight. Goods
/// that move in this time have a value of zero. An error in this time ends only the
/// extra days, because the values of the counted days are complete.
///
/// # Errors
///
/// Returns [stopped](SimError::is_stopped) at any time, and every other error of the
/// planner and the observer in the counted days. Returns an invalid
/// plan, invalid start data or a date outside the clock if the inputs do not
/// fit together.
pub fn simulate(
    factory: &Factory<'_>,
    trial: &TrialPlan<'_>,
    world: World,
    planner: &mut impl Planner,
    observer: &mut impl Observer,
) -> Result<Ended, SimError> {
    simulate_with_records(
        factory,
        trial,
        world,
        planner,
        observer,
        (0, 0),
        |_, _, _, _, _| Ok(()),
    )
    .map(|(ended, ())| ended)
}

/// Reads the waits and late paths at the counted cutoff before extra work replaces them.
pub(crate) fn simulate_with_records<T>(
    factory: &Factory<'_>,
    trial: &TrialPlan<'_>,
    world: World,
    planner: &mut impl Planner,
    observer: &mut impl Observer,
    event_limits: (usize, usize),
    read: impl FnOnce(&Waits, &OrderBook, &[Sale], &[LateLine], SchedTime) -> Result<T, SimError>,
) -> Result<(Ended, T), SimError> {
    let mut nobody = NoObserver;
    let mut engine = Engine::new(factory, trial, world, planner, observer, event_limits)?;
    let counted_end = engine.counted_end;
    while let Some(now) = engine.next_time().filter(|now| *now < counted_end) {
        engine.second(now)?;
    }
    engine.last_second(counted_end)?;
    engine.world.expire_bookings(trial.end_date);
    engine.observer.close(&engine.world)?;

    engine.record_open_work(counted_end)?;
    engine.trial_end = counted_end;
    let mut late_lines = engine.late_lines(counted_end, trial.end_date)?;
    let counted = read(
        &engine.waits,
        &engine.orders,
        engine.world.sales(),
        &late_lines,
        counted_end,
    )?;

    engine.orders.discard_events();
    let mut ended_early = None;
    let mut end_at = counted_end;
    let extra = engine.open_sales > 0 && counted_end < engine.end_at;
    if extra {
        drop(late_lines);
        engine.observer = &mut nobody;
        let mut now = counted_end;
        let end = loop {
            let done = engine.second(now);
            if done.is_err() || engine.open_sales == 0 {
                break done;
            }
            if let Some(next) = engine.next_time().filter(|next| *next < engine.end_at) {
                now = next;
            } else {
                now = engine.end_at;
                break engine.last_second(now);
            }
        };
        end_at = now;
        if let Err(reason) = end {
            if reason.is_stopped() {
                return Err(reason);
            }
            ended_early = Some(EarlyEnd {
                date: engine.clock.date_at(now)?,
                reason,
            });
        }
        let mut last_date = trial.last_date;
        if let Some(end) = &ended_early {
            last_date = end.date;
            end_at = engine.clock.day(last_date)?.first_midnight_at;
        }
        // A shipment can end the extra days before the last allowed day.
        let today = if end_at < engine.end_at {
            engine.clock.date_at(end_at)?
        } else {
            last_date
        };
        engine.world.expire_bookings(today);
        engine.record_open_work(end_at)?;
        engine.trial_end = end_at;
        late_lines = engine.late_lines(end_at, last_date)?;
    }
    Ok((
        Ended {
            late_lines,
            waits: engine.waits,
            orders: engine.orders,
            end_at,
            world: engine.world,
            ended_early,
        },
        counted,
    ))
}

/// The end of a trial.
#[derive(Debug)]
pub struct Ended {
    /// The last state of the factory. After an early end only its shipments are complete.
    pub world: World,
    /// What each order and each sale waited for, also in the extra days.
    pub waits: Waits,
    /// The real orders and the changes between the plans.
    pub orders: OrderBook,
    /// End of the last second.
    pub end_at: SchedTime,
    /// Each late or open sales line of the counted days with its path, by line.
    pub late_lines: Vec<LateLine>,
    /// Absent if the trial shipped every counted sale or used all extra days.
    pub ended_early: Option<EarlyEnd>,
}

/// An error that ended the extra days of a trial.
#[derive(Debug)]
pub struct EarlyEnd {
    /// The extra days end before this date.
    pub date: NaiveDate,
    /// Why the factory could not work on.
    pub reason: SimError,
}

/// Physical events. They can happen several times in one second, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    OperationEnds(JobId, usize),
    RepairEnds(usize),
    StationStops(usize),
    PurchaseArrives(PurchaseId),
    TransferArrives(TransferId),
    GoodsUsable(SupplyKey),
}

/// Events of the planner. They happen once in one second, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PlanEvent {
    NewPromise(SupplyKey),
    Replan(NaiveDate),
    Reschedule(NaiveDate),
    PlacePurchase(PlannedOrderId),
}

/// Something that can perhaps happen now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    /// A transfer, by its scheduled departure.
    Transfer(SchedTime, TransferId),
    /// A sale, by its place in the line.
    Sale(usize),
    /// The start of an operation.
    Start(Place),
}

/// Where operations wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    /// Operations without work need no station.
    NoStation,
    /// Station by its position in the order of the durable keys.
    Station(usize),
}

#[derive(Debug, Default)]
struct Checks {
    transfers: BTreeSet<(SchedTime, TransferId)>,
    sales: BTreeSet<usize>,
    starts: BTreeSet<Place>,
}

impl Checks {
    fn add(&mut self, check: Check) {
        match check {
            Check::Transfer(at, id) => self.transfers.insert((at, id)),
            Check::Sale(rank) => self.sales.insert(rank),
            Check::Start(place) => self.starts.insert(place),
        };
    }

    fn is_empty(&self) -> bool {
        self.transfers.is_empty() && self.sales.is_empty() && self.starts.is_empty()
    }
}

struct StationData<'a> {
    id: &'a sched_core::ExtKey,
    key: &'a str,
    calendar: &'a [TimeInterval],
    efficiency: Decimal,
    stops: Option<StationStopList<'a>>,
    // The stop that comes next or whose repair runs.
    stop: Option<TimeInterval>,
}

struct Engine<'a, P> {
    clock: &'a SimClock,
    schedule: &'a StaticSchedule,
    processing_days: &'a BTreeMap<NodeKey, u32>,
    names: &'a Names,
    whole_items: &'a BTreeSet<ExtKey>,
    made_items: &'a BTreeSet<NodeKey>,
    scope: MaterialScope,
    release: &'a ReleaseRule,
    random: Option<&'a RandomEvents>,
    short_production: bool,
    routes: BTreeMap<&'a str, &'a [SchedOperation]>,
    site_days: BTreeMap<&'a str, &'a [SiteWorkingDay]>,
    stations: Vec<StationData<'a>>,
    station_numbers: BTreeMap<&'a sched_core::ExtKey, usize>,
    // Sales in the order of need date, priority and key.
    sales: Vec<SaleId>,
    // Need dates of the sales that the trial waits for.
    counted: std::ops::Range<NaiveDate>,
    // Counted sales that are not shipped.
    open_sales: usize,
    counted_end: SchedTime,
    // The last possible end, after all extra days.
    end_date: NaiveDate,
    end_at: SchedTime,
    // Every schedule, also the one of each plan.
    schedules: Vec<(SchedTime, NaiveDate)>,

    world: World,
    planner: &'a mut P,
    observer: &'a mut dyn Observer,
    events: BTreeSet<(SchedTime, Event)>,
    plan_events: BTreeSet<(SchedTime, PlanEvent)>,
    // Times at which a check can have another answer.
    wakes: BTreeSet<(SchedTime, Check)>,
    checks: Checks,
    // Checks that wait for units of a node.
    waiting: BTreeMap<Arc<PoolNodeKey>, BTreeSet<Check>>,
    // Stations whose next operation is due but cannot start.
    overdue: BTreeSet<usize>,
    // The present schedule ends here. The next one replaces every wake-up.
    until: (SchedTime, NaiveDate),
    places: BTreeMap<(WorkRef, usize), Place>,
    earliest_starts: BTreeMap<PlannedOrderId, SchedTime>,
    dispatches: BTreeMap<TransferId, ScheduledDispatch>,
    // Times of the sales in the present schedule, and the sales that it does not know.
    sale_times: BTreeMap<SaleId, SchedTime>,
    unknown_sales: BTreeSet<SaleId>,
    // No decision reads these records.
    waits: Waits,
    orders: OrderBook,
    // Set before the walk over the late sales.
    trial_end: SchedTime,
}

impl<'a, P: Planner> Engine<'a, P> {
    fn new(
        factory: &Factory<'a>,
        trial: &TrialPlan<'a>,
        world: World,
        planner: &'a mut P,
        observer: &'a mut dyn Observer,
        event_limits: (usize, usize),
    ) -> Result<Self, SimError> {
        let Factory {
            clock,
            schedule,
            processing_days,
            names,
            whole_items,
            made_items,
        } = *factory;
        let midnight = |date| Ok::<_, SimError>(clock.day(date)?.first_midnight_at);
        // Results end at the first one, as in [crate::basis::Period].
        let counted_end = clock.day(trial.end_date)?.first_midnight_at;
        let end_at = clock.day(trial.last_date)?.first_midnight_at;
        if counted_end > end_at {
            return Err(error::invalid_start(
                "the extra days must follow the counted days",
            ));
        }
        let times = |dates: &[NaiveDate]| {
            let mut rows = Vec::with_capacity(dates.len());
            for &date in dates {
                rows.push((midnight(date)?, date));
            }
            if !rows.is_sorted_by(|a, b| a < b) || rows.last().is_some_and(|(at, _)| *at >= end_at)
            {
                return Err(error::invalid_start(
                    "the dates of the plans and schedules must ascend and end before the run",
                ));
            }
            Ok(rows)
        };
        let replans = times(trial.replan_dates)?;
        let schedules: BTreeSet<_> = times(trial.schedule_dates)?.into_iter().collect();
        if schedules.first() < replans.first() && !schedules.is_empty() {
            return Err(error::invalid_start(
                "the first schedule must not be before the first plan",
            ));
        }
        let reschedules = schedules
            .iter()
            .filter(|row| replans.binary_search(row).is_err())
            .map(|&(at, date)| (at, PlanEvent::Reschedule(date)));
        let plan_events = replans
            .iter()
            .map(|&(at, date)| (at, PlanEvent::Replan(date)))
            .chain(reschedules)
            .collect();
        let schedules = schedules
            .iter()
            .chain(&replans)
            .copied()
            .collect::<BTreeSet<_>>();

        let mut sales: Vec<_> = (0..world.sales().len()).map(SaleId).collect();
        sales.sort_by_key(|id| {
            let order = &world.sales()[id.0].order;
            (order.need_date, order.priority, *id)
        });
        let counted = trial.counted_from..trial.end_date;
        let open = world
            .sales()
            .iter()
            .filter(|sale| sale.shipped_at.is_none() && counted.contains(&sale.order.need_date));
        let open_sales = open.count();
        let stations = stations(schedule, &world, trial.events)?;
        let mut engine = Self {
            clock,
            schedule,
            processing_days,
            names,
            whole_items,
            made_items,
            scope: trial.scope,
            release: trial.release,
            random: trial.events,
            short_production: trial.short_production,
            routes: schedule
                .operations
                .iter()
                .map(|(id, route)| (id.0.as_str(), route.as_slice()))
                .collect(),
            site_days: schedule
                .site_day_tables
                .iter()
                .map(|table| (table.id.0.as_str(), table.working_days.as_slice()))
                .collect(),
            station_numbers: stations.iter().map(|s| s.id).zip(0..).collect(),
            stations,
            sales,
            counted,
            open_sales,
            counted_end,
            end_date: trial.last_date,
            end_at,
            plan_events,
            schedules: schedules.into_iter().collect(),
            waits: Waits::new(&world),
            orders: OrderBook::new(&world, event_limits),
            trial_end: end_at,
            world,
            planner,
            observer,
            events: BTreeSet::new(),
            wakes: BTreeSet::new(),
            checks: Checks::default(),
            waiting: BTreeMap::new(),
            overdue: BTreeSet::new(),
            until: (end_at, trial.last_date),
            places: BTreeMap::new(),
            earliest_starts: BTreeMap::new(),
            dispatches: BTreeMap::new(),
            sale_times: BTreeMap::new(),
            unknown_sales: BTreeSet::new(),
        };
        for index in 0..engine.stations.len() {
            #[cfg(feature = "test-util")]
            if let Some((station, stop)) = trial.events.and_then(|e| e.station_failure.as_ref())
                && engine.stations[index].id == station
            {
                engine.stations[index].stop = Some(*stop);
                engine
                    .events
                    .insert((stop.start_at, Event::StationStops(index)));
                continue;
            }
            engine.plan_stop(index);
        }
        let open: Vec<_> = engine.world.purchases().keys().copied().collect();
        for id in open {
            // The promises of the first day are still ahead.
            engine.expect_purchase(SchedTime(-1), id)?;
        }
        let open: Vec<_> = engine.world.transfers().keys().copied().collect();
        for id in open {
            engine.expect_transfer(SchedTime(-1), id)?;
        }
        Ok(engine)
    }

    fn next_time(&self) -> Option<SchedTime> {
        let events = self.events.first().map(|(at, _)| *at);
        let plans = self.plan_events.first().map(|(at, _)| *at);
        let wakes = self.wakes.first().map(|(at, _)| *at);
        [events, plans, wakes].into_iter().flatten().min()
    }

    fn second(&mut self, now: SchedTime) -> Result<(), SimError> {
        self.observer.advance(now)?;
        let mut first_pass = true;
        loop {
            self.physical_events(now)?;
            if first_pass {
                while let Some((_, event)) = pop_at(&mut self.plan_events, now) {
                    match event {
                        PlanEvent::NewPromise(supply) => self.new_promise(supply),
                        PlanEvent::Replan(date) => {
                            self.take_plan(now, date)?;
                            self.release_orders(now, date)?;
                            self.leave_out_losses(now, Some(date))?;

                            self.follow_schedule(now, date)?;
                        }
                        PlanEvent::Reschedule(date) => self.follow_schedule(now, date)?,
                        PlanEvent::PlacePurchase(lot) => {
                            let today = self.clock.date_at(now)?;
                            let id = self.observer.place_purchase(&mut self.world, lot, today)?;
                            let row = &self.world.purchases()[&id];
                            self.orders.add(
                                SupplyKey::Purchase(id),
                                &row.node,
                                Some(today),
                                row.receipt_date,
                                row.quantity,
                            );
                            self.expect_purchase(now, id)?;
                        }
                    }
                }
                first_pass = false;
            }
            while let Some((_, check)) = pop_at(&mut self.wakes, now) {
                self.checks.add(check);
            }
            while let Some((_, id)) = self.checks.transfers.pop_first() {
                self.try_dispatch(now, id)?;
            }
            self.ship_sales(now)?;
            while let Some(place) = self.checks.starts.pop_first() {
                match place {
                    Place::NoStation => self.start_without_station(now)?,
                    Place::Station(index) => self.start_next(now, index)?,
                }
            }
            if cfg!(debug_assertions) {
                self.world.check();
                self.waits.check(&self.world);
                self.observer.check(&self.world)?;
            }
            // Other events of this second can still make the due operation
            // ready. Only after them, a station takes a later one.
            let quiet = self.checks.is_empty() && !has_at(&self.events, now);
            if quiet && !self.start_another(now)? && self.checks.is_empty() {
                return Ok(());
            }
        }
    }

    // Work ends, goods arrive and sales ship at the end of the counted days and of the
    // trial. Nothing starts.
    fn last_second(&mut self, now: SchedTime) -> Result<(), SimError> {
        self.observer.advance(now)?;
        self.physical_events(now)?;
        while let Some((_, check)) = pop_at(&mut self.wakes, now) {
            self.checks.add(check);
        }
        self.ship_sales(now)?;
        if cfg!(debug_assertions) {
            self.world.check();
            self.observer.check(&self.world)?;
        }
        Ok(())
    }

    fn physical_events(&mut self, now: SchedTime) -> Result<(), SimError> {
        while let Some((_, event)) = pop_at(&mut self.events, now) {
            match event {
                Event::OperationEnds(job, operation) => self.end_operation(now, job, operation)?,
                Event::RepairEnds(index) => {
                    self.world.set_down(self.stations[index].id, None);
                    self.checks.add(Check::Start(Place::Station(index)));
                    self.plan_stop(index);
                }
                Event::StationStops(index) => self.stop_station(index)?,
                Event::PurchaseArrives(id) => {
                    let node = self.purchase(id).node.clone();
                    let usable_at = self.purchase_usable_at(&node, id)?.max(now);
                    self.observer
                        .receive_purchase(&mut self.world, id, usable_at)?;
                    self.goods_usable(usable_at, SupplyKey::Purchase(id));
                }
                Event::TransferArrives(id) => {
                    let node = self.transfer(id).node.clone();
                    let usable_at = self.ready_after(now, &node)?;
                    self.observer
                        .receive_transfer(&mut self.world, id, usable_at)?;
                    self.goods_usable(usable_at, SupplyKey::Transfer(id));
                }
                Event::GoodsUsable(supply) => {
                    let lot = self.observer.release(&mut self.world, supply)?;
                    self.waits.arrived(supply, &lot, now);
                    self.more_units(&lot.node);
                }
            }
        }
        Ok(())
    }

    fn goods_usable(&mut self, at: SchedTime, supply: SupplyKey) {
        self.events.insert((at, Event::GoodsUsable(supply)));
    }

    // Units of a node became usable or free, so everybody who waits looks again.
    fn more_units(&mut self, node: &PoolNodeKey) {
        for check in self.waiting.remove(node).into_iter().flatten() {
            self.checks.add(check);
        }
    }

    fn wait_for_units(&mut self, needs: &[(NeedKey, Decimal)], check: Check) {
        for (key, _) in needs {
            if let Some(need) = self.world.assignments().need(*key) {
                self.waiting
                    .entry(need.shared_node())
                    .or_default()
                    .insert(check);
            }
        }
    }

    // The next schedule drops every wake-up, so later ones have no effect.
    fn wake(&mut self, at: SchedTime, check: Check) {
        if at <= self.until.0 {
            self.wakes.insert((at, check));
        }
    }

    // ---- Plans ----

    // Replaces all planned orders and their claims. Real orders stay.
    fn take_plan(&mut self, now: SchedTime, date: NaiveDate) -> Result<(), SimError> {
        #[cfg(feature = "test-util")]
        if self.observer.change_sales(date, &mut self.world) {
            self.sales = (0..self.world.sales().len()).map(SaleId).collect();
            self.sales.sort_by_key(|id| {
                let row = &self.world.sales()[id.0].order;
                (row.need_date, row.priority, *id)
            });
            self.open_sales = self
                .world
                .sales()
                .iter()
                .filter(|s| s.shipped_at.is_none() && self.counted.contains(&s.order.need_date))
                .count();
        }

        self.world.expire_bookings(date);
        let plan = self.planner.plan(date, now, &self.world)?;
        self.world.apply_plan(plan)?;
        self.waits.planned();
        let shown = self.planner.shows_until(date);
        self.orders
            .planned(date, self.world.lots(), &self.counted, shown, self.observer)?;
        self.observer.planned(&self.world);
        self.plan_events
            .retain(|(_, event)| !matches!(event, PlanEvent::PlacePurchase(_)));
        Ok(())
    }

    // Makes the orders of the release window real. The schedule of this day sees them.
    fn release_orders(&mut self, now: SchedTime, date: NaiveDate) -> Result<(), SimError> {
        let releases = self.release.releases(date, self.world.lots());
        for lot in releases.transfers {
            if self.world.can_order(lot) {
                let id = self.observer.order_transfer(&mut self.world, lot)?;
                let row = &self.world.ordered()[&id];
                self.orders.add(
                    SupplyKey::Transfer(id),
                    &row.node,
                    Some(date),
                    row.receipt_date,
                    row.quantity,
                );
                let needs = self.world.assignments().of_transfer(id);
                let keys = needs.iter().map(|(key, _)| *key);
                self.waits.rename(keys, &self.world);
            }
        }
        for (day, lot) in releases.purchases {
            // A purchase after the last day has no effect.
            if day < self.end_date {
                let at = if day > date {
                    self.clock.day(day)?.first_midnight_at
                } else {
                    now
                };
                self.plan_events.insert((at, PlanEvent::PlacePurchase(lot)));
            }
        }
        Ok(())
    }

    // Lets the orders of the window run without the lost units that come too late for them.
    fn leave_out_losses(
        &mut self,
        now: SchedTime,
        plan: Option<NaiveDate>,
    ) -> Result<(), SimError> {
        if !self.short_production {
            return Ok(());
        }
        for order in self.world.orders_behind_losses() {
            let order = match order {
                // The lot becomes real now, because the schedule
                // would let it wait for all its parts.
                SupplyKey::Planned(id) => {
                    let Some(date) = plan else {
                        continue;
                    };
                    let lot = &self.world.lots()[&id];
                    if !self.release.starts_before_next_plan(date, lot)
                        || !self
                            .world
                            .can_start_short(id, &needs_of(self.planner, self.whole_items))?
                    {
                        continue;
                    }
                    self.waits.keep_time(id, &lot.node);
                    SupplyKey::Job(self.create_job(now, id)?)
                }
                order => order,
            };
            let effects = self
                .world
                .leave_out_losses(order, &needs_of(self.planner, self.whole_items))?;
            self.follow_loss(now, effects)?;
        }
        Ok(())
    }

    // Takes a new schedule. Every transfer, sale and station looks at its goods again.
    fn follow_schedule(&mut self, now: SchedTime, date: NaiveDate) -> Result<(), SimError> {
        let next = self.schedules.partition_point(|(at, _)| *at <= now);
        let end = (self.end_at, self.end_date);
        self.until = self.schedules.get(next).copied().unwrap_or(end);
        let mut schedule = self.planner.schedule(date, now, &self.world)?;
        self.wakes.clear();
        self.waiting.clear();
        self.overdue.clear();
        self.checks = Checks::default();
        let mut jobs = BTreeSet::new();
        for row in &schedule.operations {
            if row.operation == 0
                && let WorkRef::Planned(id) = row.work
                && let Some(lot) = self.world.lots().get(&id)
                && self
                    .release
                    .release_job(date, lot, self.clock.date_at(row.start_at)?)
            {
                jobs.insert(id);
            }
        }
        self.sale_times = std::mem::take(&mut schedule.sale_times);
        self.unknown_sales = (self.world.sales().iter().enumerate())
            .filter(|(_, sale)| !self.planner.knows_sale(&sale.order, date))
            .map(|(index, _)| SaleId(index))
            .collect();
        self.set_schedule(now, schedule)?;
        for id in jobs {
            self.create_job(now, id)?;
        }
        self.leave_out_losses(now, None)?;
        for (rank, id) in self.sales.iter().enumerate() {
            let sale = &self.world.sales()[id.0];
            if sale.order.need_date > self.until.1 {
                break;
            }
            if sale.shipped_at.is_none() {
                // A sale that the schedule does not know has no time there.
                let by_schedule =
                    self.world.assignments().shared() && !self.unknown_sales.contains(id);
                let at = if by_schedule {
                    let Some(&at) = self.sale_times.get(id) else {
                        continue;
                    };
                    at
                } else if sale.order.need_date > date {
                    self.clock.day(sale.order.need_date)?.first_midnight_at
                } else {
                    now
                };
                self.wakes.insert((at, Check::Sale(rank)));
            }
        }
        self.observer.scheduled(&self.world);
        Ok(())
    }

    fn set_schedule(&mut self, now: SchedTime, schedule: Schedule) -> Result<(), SimError> {
        let Schedule {
            mut operations,
            transfers,
            earliest_starts,
            hours,
            ..
        } = schedule;
        // The sort is stable, so the sort key of the operation decides equal starts.
        operations.sort_by_key(|row| row.start_at);
        let mut places = BTreeMap::new();
        let mut queues = BTreeMap::<_, Vec<_>>::new();
        let mut without_station = Vec::new();
        for row in operations {
            let known = match row.work {
                WorkRef::Job(id) => self.world.jobs().get(&id).map(|job| {
                    let status = job.operations.get(row.operation).map(|o| &o.status);
                    status == Some(&OperationStatus::Waiting)
                }),
                WorkRef::Planned(id) => {
                    let lot = self.world.lots().get(&id);
                    lot.map(|lot| row.operation < lot.operations)
                }
            };
            let place = match &row.station {
                Some(id) => {
                    let index = self.station_numbers.get(id);
                    index.map(|index| Place::Station(*index))
                }
                None => Some(Place::NoStation),
            };
            let (Some(true), Some(place)) = (known, place) else {
                return Err(error::invalid_plan(format!("the factory has no {row:?}")));
            };
            let entry = QueuedOperation {
                work: row.work,
                operation: row.operation,
                start_at: row.start_at,
                end_at: row.end_at,
            };
            if places.insert((row.work, row.operation), place).is_some() {
                return Err(error::invalid_plan(format!("{entry:?} appears twice")));
            }
            match row.station {
                Some(id) => queues.entry(id).or_default().push(entry),
                None => without_station.push(entry),
            }
        }
        self.world.set_queues(queues, without_station);
        self.world.set_hours(hours);
        self.places = places;
        self.earliest_starts = earliest_starts;
        self.waits
            .scheduled(&self.world, &self.earliest_starts, now, self.until.0);
        self.dispatches = transfers
            .into_iter()
            .map(|row| (row.transfer, row))
            .collect();
        let planned: Vec<_> = self
            .dispatches
            .values()
            .map(|t| (t.dispatch_at, t.transfer))
            .collect();
        for (at, id) in planned {
            if !self.world.ordered().contains_key(&id) {
                return Err(error::invalid_plan(format!("{id:?} does not wait")));
            }
            self.wake(at.max(now), Check::Transfer(at, id));
        }
        self.checks.add(Check::Start(Place::NoStation));
        for index in 0..self.stations.len() {
            self.checks.add(Check::Start(Place::Station(index)));
        }
        Ok(())
    }

    // ---- Purchases and transfers ----

    fn purchase(&self, id: PurchaseId) -> &Purchase {
        let Some(purchase) = self.world.purchases().get(&id) else {
            unreachable!("only a purchase on its way has an event, not {id:?}")
        };
        purchase
    }

    fn transfer(&self, id: TransferId) -> &Transfer {
        let Some(transfer) = self.world.transfers().get(&id) else {
            unreachable!("only a transfer on its way has an event, not {id:?}")
        };
        transfer
    }

    // Draws the real date of a purchase and waits for its arrival. New
    // promises up to `passed` have been made.
    fn expect_purchase(&mut self, passed: SchedTime, id: PurchaseId) -> Result<(), SimError> {
        let purchase = self.purchase(id);
        let promised = purchase.promised_date;
        let mut arrival = promised;
        if let Some(random) = self.random {
            let key = self.order_key(&purchase.node, purchase.count)?;
            let days = random.purchase_days_late(key, purchase)?;
            let vendor = purchase.vendor_id.as_ref();
            arrival = promised
                .checked_add_days(Days::new(days.into()))
                .and_then(|date| random.after_outage(self.clock.start_date(), vendor, date))
                .ok_or_else(|| error::outside_clock(format!("the arrival of {id:?}")))?;
        }
        let record = PurchaseRecord {
            node: purchase.node.clone(),
            vendor_id: purchase.vendor_id.clone(),
            ordered_on: purchase.issue_date,
            // The planner of an overdue purchase knows only the start date.
            promised_on: purchase.receipt_date,
            arrives_on: arrival,
        };
        self.waits.purchases.insert(id, record);
        if arrival > promised {
            let known = !self.promise(passed, promised, SupplyKey::Purchase(id))?;
            let promised = if known { arrival } else { promised };
            self.world.set_purchase_dates(id, promised, arrival);
        }
        // A later arrival is after the last extra day and can be after the clock.
        if arrival <= self.end_date {
            let site = &self.purchase(id).node.site_location_id;
            let at = self.clock.cutoff(site, arrival)?.max(passed);
            self.events.insert((at, Event::PurchaseArrives(id)));
        }
        Ok(())
    }

    // Plans the new promise at the midnight of the old one. Returns false if
    // that midnight is over, so the planner must know the real date at once.
    fn promise(
        &mut self,
        passed: SchedTime,
        promised: NaiveDate,
        supply: SupplyKey,
    ) -> Result<bool, SimError> {
        if promised >= self.end_date {
            return Ok(true);
        }
        let at = self.clock.day(promised)?.first_midnight_at;
        if at > passed {
            self.plan_events.insert((at, PlanEvent::NewPromise(supply)));
        }
        Ok(at > passed)
    }

    fn new_promise(&mut self, supply: SupplyKey) {
        match supply {
            SupplyKey::Purchase(id) => {
                let arrival = self.purchase(id).arrival_date;
                self.world.set_purchase_dates(id, arrival, arrival);
            }
            SupplyKey::Transfer(id) => {
                let arrival = self.transfer(id).arrival_at;
                self.world.set_transfer_times(id, arrival, arrival);
            }
            SupplyKey::Planned(_) | SupplyKey::Job(_) => {
                unreachable!("{supply:?} has no promise")
            }
        }
    }

    // MRP counts working days from the receipt date, and the scheduler adds the cutoff.
    fn purchase_usable_at(
        &self,
        node: &PoolNodeKey,
        id: PurchaseId,
    ) -> Result<SchedTime, SimError> {
        let received = self.clock.day(self.purchase(id).arrival_date)?;
        self.ready_after(received.first_midnight_at, node)
    }

    // The same rule as in the scheduler.
    fn ready_after(&self, finish: SchedTime, node: &PoolNodeKey) -> Result<SchedTime, SimError> {
        let site = &node.site_location_id;
        let lag = EdgeLag::WorkingDays {
            site_day_table_id: sched_core::ExtKey(site.0.clone()),
            days: self.processing_days_of(node),
        };
        ready_after(finish, &lag, self.working_days(site)?, SchedTime(i64::MAX))
            .ok_or_else(|| no_working_day(site))
    }

    fn processing_days_of(&self, node: &PoolNodeKey) -> u32 {
        let key = NodeKey {
            item_id: node.item_id.clone(),
            site_location_id: node.site_location_id.clone(),
        };
        self.processing_days.get(&key).copied().unwrap_or(0)
    }

    fn working_days(&self, site: &ExtKey) -> Result<&'a [SiteWorkingDay], SimError> {
        self.site_days
            .get(site.0.as_str())
            .copied()
            .ok_or_else(|| no_working_day(site))
    }

    fn try_dispatch(&mut self, now: SchedTime, id: TransferId) -> Result<(), SimError> {
        let (Some(row), Some(plan)) = (self.dispatches.get(&id), self.world.ordered().get(&id))
        else {
            return Ok(());
        };
        let check = Check::Transfer(row.dispatch_at, id);
        let destination = plan.node.site_location_id.clone();
        if !self.world.can_dispatch(id)? {
            let needs = self.world.assignments().of_transfer(id);
            self.wait_for_units(&needs, check);
            return Ok(());
        }
        let dst_days = self.working_days(&destination)?;
        let route = TransferRoute {
            src_days: self.working_days(&ExtKey(row.origin.0.clone()))?,
            dst_days,
            local_days: &self.schedule.local_days,
            transit_days: row.transit_days,
        };
        let trip = route
            .first_trip(now)
            .ok_or_else(|| no_working_day(&destination))?;
        if trip.dispatch_at > now {
            self.wake(trip.dispatch_at, check);
            return Ok(());
        }
        // The departure of the last schedule already waits for late goods.
        let planned_at = self.clock.midnight(plan.release_date);
        let transit_days = row.transit_days;
        let needs = self.world.assignments().of_transfer(id);
        let goods = self.waits.take(&self.world, &needs)?;
        self.observer.dispatch(&mut self.world, id, trip)?;
        self.orders.closed(SupplyKey::Transfer(id), now);
        self.expect_transfer(now, id)?;
        if let Some(record) = self.waits.transfers.get_mut(&id) {
            record.planned_at = Some(planned_at);
            record.transit_days = Some(transit_days);
            record.goods = goods;
        }
        Ok(())
    }

    // Draws the real arrival of a transfer on its way and waits for it. New promises up to
    // `passed` have been made.
    fn expect_transfer(&mut self, passed: SchedTime, id: TransferId) -> Result<(), SimError> {
        let row = self.transfer(id);
        let expected = row.promised_arrival_at;
        let mut arrival = expected;
        let dst_days = self.working_days(&row.node.site_location_id)?;
        if let Some(random) = self.random
            && let Some(late) = random.transfers
        {
            let row = self.transfer(id);
            let key = self.order_key(&row.node, row.count)?;
            let key = TransferKey {
                item: key.item,
                source_site: name_of(&self.names.sites, &row.origin_site_location_id)?,
                destination_site: key.site,
                number: key.number,
            };
            let days = events::transfer_days_late(random.trial, key, late);
            if days > 0 {
                // A delay past the clock is also past the run, so the goods never arrive.
                arrival = add_local_days(&self.schedule.local_days, arrival, days)
                    .and_then(|at| first_open(dst_days, at))
                    .unwrap_or(self.clock.end_at());
                let date = self.clock.date_at(expected)?;
                let known = !self.promise(passed, date, SupplyKey::Transfer(id))?;
                let promised = if known { arrival } else { expected };
                self.world.set_transfer_times(id, promised, arrival);
            }
        }
        let row = self.transfer(id);
        let record = TransferRecord {
            node: row.node.clone(),
            origin_site_location_id: row.origin_site_location_id.clone(),
            planned_at: None,
            transit_days: None,
            goods: None,
            departed_at: row.dispatched_at,
            promised_at: row.first_promised_at,
            arrives_at: arrival,
        };
        self.waits.transfers.insert(id, record);
        self.events.insert((arrival, Event::TransferArrives(id)));
        Ok(())
    }

    // A sale that the last schedule does not know takes only free units: the usable stock
    // without the units that this schedule still takes before the next one.
    fn can_ship(&self, id: SaleId) -> Result<bool, SimError> {
        let shared = self.world.assignments().shared();
        if !shared || !self.unknown_sales.contains(&id) || !self.world.can_ship(id)? {
            return self.world.can_ship(id);
        }
        self.free_for(self.world.assignments().of_sale(id), self.until.0, None)
    }

    // Protect earlier slots on the same stock, counting each open need once.
    fn free_for(
        &self,
        wanted: Vec<(NeedKey, Decimal)>,
        until: SchedTime,
        own: Option<WorkRef>,
    ) -> Result<bool, SimError> {
        let world = &self.world;
        let assignments = world.assignments();
        let mut takes = BTreeMap::new();
        let queues = world.stations().values().map(|station| &station.queue);
        for entry in queues.chain([world.without_station()]).flatten() {
            let open = match entry.work {
                WorkRef::Job(id) => world.jobs().contains_key(&id),
                WorkRef::Planned(id) => world.lots().contains_key(&id),
            };
            if Some(entry.work) != own && open && entry.start_at < until {
                takes.extend(world.parts(entry.work, entry.operation, self.scope));
            }
        }
        for (id, row) in &self.dispatches {
            if row.dispatch_at < until && world.ordered().contains_key(id) {
                takes.extend(assignments.of_transfer(*id));
            }
        }
        for (id, at) in &self.sale_times {
            if *at < until {
                takes.extend(assignments.of_sale(*id));
            }
        }
        let nodes: BTreeSet<_> = wanted
            .iter()
            .filter_map(|(key, _)| assignments.need(*key).map(|need| need.node()))
            .collect();
        takes.retain(|key, _| {
            assignments
                .need(*key)
                .is_some_and(|need| nodes.contains(need.node()))
        });
        takes.extend(wanted);
        let takes: Vec<_> = takes.into_iter().collect();
        assignments.covers(world.stock(), &takes)
    }

    fn ship_sales(&mut self, now: SchedTime) -> Result<(), SimError> {
        while let Some(rank) = self.checks.sales.pop_first() {
            let id = self.sales[rank];
            if self.can_ship(id)? {
                let needs = self.world.assignments().of_sale(id);
                if let Some(goods) = self.waits.take(&self.world, &needs)? {
                    self.waits.sales.insert(id, goods);
                }
                self.observer.ship(&mut self.world, id, now)?;
                let need_date = self.world.sales()[id.0].order.need_date;
                self.open_sales -= usize::from(self.counted.contains(&need_date));
            } else {
                let needs = self.world.assignments().of_sale(id);
                self.wait_for_units(&needs, Check::Sale(rank));
            }
        }
        Ok(())
    }

    // ---- Stations ----

    fn plan_stop(&mut self, index: usize) {
        let station = &mut self.stations[index];
        station.stop = station.stops.as_mut().and_then(Iterator::next);
        if let Some(stop) = station.stop {
            self.events
                .insert((stop.start_at, Event::StationStops(index)));
        }
    }

    fn stop_station(&mut self, index: usize) -> Result<(), SimError> {
        let station = &self.stations[index];
        let Some(stop) = station.stop else {
            unreachable!("station {} stops without a stop", station.key)
        };
        let (id, calendar) = (station.id, station.calendar);
        if let Some((job, operation)) = self.world.stations()[id].running {
            let row = &self.world.jobs()[&job];
            let OperationStatus::Running(run) = &row.operations[operation].status else {
                unreachable!("the operation on station {} runs", station.key)
            };
            let old_end = run.end_at;
            let step = self.step(&row.bom_revision_id, operation)?;
            let run = resume(calendar, self.clock.end_at(), step, run, stop).ok_or_else(|| {
                error::outside_clock(format!("the end of the work on station {}", station.key))
            })?;
            self.events
                .remove(&(old_end, Event::OperationEnds(job, operation)));
            self.events
                .insert((run.end_at, Event::OperationEnds(job, operation)));
            self.world.change_run(job, operation, run);
        }
        self.waits.stops.push((id.clone(), stop));
        self.observer
            .stop_station(&mut self.world, id, stop.end_at)?;
        self.events.insert((stop.end_at, Event::RepairEnds(index)));
        Ok(())
    }

    fn step(&self, revision: &ExtKey, operation: usize) -> Result<&'a SchedOperation, SimError> {
        self.routes
            .get(revision.0.as_str())
            .and_then(|route| route.get(operation))
            .ok_or_else(|| {
                error::invalid_plan(format!(
                    "BOM revision {} has no operation at position {operation}",
                    revision.0
                ))
            })
    }

    fn end_operation(
        &mut self,
        now: SchedTime,
        id: JobId,
        operation: usize,
    ) -> Result<(), SimError> {
        self.observer
            .end_operation(&mut self.world, id, operation)?;
        let job = &self.world.jobs()[&id];
        let is_last = operation + 1 == job.operations.len();
        let record = self.waits.jobs.get_mut(&id);
        if let Some(record) = record.and_then(|job| job.operations.last_mut()) {
            // An operation from before the start has no record.
            record.ended_at = (record.operation == operation).then_some(now);
        }
        // The present schedule does not contain this operation if it started before the plan.
        if let OperationStatus::Done(run) = &job.operations[operation].status
            && let Some(index) = run
                .station
                .as_ref()
                .and_then(|s| self.station_numbers.get(s))
        {
            self.checks.add(Check::Start(Place::Station(*index)));
        }
        // Nobody worked on units that only pass the operation, so none of them is lost there.
        let works = !job.operations[operation].is_passed(job.units());
        if works {
            let whole = self.whole_items.contains(&job.node.item_id);
            let receipt = |units| qty::good_output(units, Decimal::ONE, Decimal::ONE, whole);
            let random = self.random.filter(|random| random.has_scrap());
            let lost = if let Some(random) = random {
                let key = self.order_key(&job.node, job.count)?;
                random.scrapped_at(key, job, operation)?.min(job.units())
            } else {
                job.planned_loss(operation)
            };
            if lost > Decimal::ZERO {
                // Until receipt the exact work can be just below the rounded promise.
                if random.is_none() && receipt(job.units() - lost)? >= job.quantity {
                    self.world.planned_loss(id, operation, lost)?;
                    self.observer.scrapped(&self.world, id, lost)?;
                } else {
                    let needs = needs_of(self.planner, self.whole_items);
                    let effects =
                        self.world
                            .scrap(id, operation, lost, self.short_production, &needs)?;
                    self.follow_loss(now, effects)?;
                }
            }
        }
        if is_last || self.world.jobs()[&id].units().is_zero() {
            return self.close_job(now, id);
        }
        if let Some(place) = self.places.get(&(WorkRef::Job(id), operation + 1)) {
            self.checks.add(Check::Start(*place));
        }
        Ok(())
    }

    // Tells what a loss changed, closes the jobs without units and looks again at the orders
    // that need fewer parts now.
    fn follow_loss(&mut self, now: SchedTime, effects: LossEffects) -> Result<(), SimError> {
        let LossEffects {
            scrapped,
            reduced,
            changed,
            canceled,
            empty,
            freed,
        } = effects;
        for (id, units) in scrapped {
            self.observer.scrapped(&self.world, id, units)?;
        }
        for order in reduced {
            self.orders.reduced(order, now);
            self.observer.reduced(order);
        }
        for order in canceled {
            self.orders.closed(order, now);
            if let SupplyKey::Job(id) = order {
                self.forget_places(id);
            }
        }
        for id in empty {
            self.close_job(now, id)?;
        }
        for node in freed {
            self.more_units(&node);
        }
        for order in changed {
            match order {
                SupplyKey::Job(id) => {
                    let first = (WorkRef::Job(id), 0)..=(WorkRef::Job(id), usize::MAX);
                    let places = self.places.range(first);
                    for (_, place) in places {
                        self.checks.add(Check::Start(*place));
                    }
                }
                SupplyKey::Transfer(id) => {
                    let row = self.dispatches.get(&id);
                    // An earlier check would send the goods before their scheduled departure.
                    if let Some(row) = row.filter(|row| row.dispatch_at <= now) {
                        self.checks.add(Check::Transfer(row.dispatch_at, id));
                    }
                }
                SupplyKey::Planned(_) | SupplyKey::Purchase(_) => {}
            }
        }
        Ok(())
    }

    fn forget_places(&mut self, id: JobId) {
        let places = (WorkRef::Job(id), 0)..=(WorkRef::Job(id), usize::MAX);
        let known: Vec<_> = self.places.range(places).map(|(key, _)| *key).collect();
        for key in known {
            self.places.remove(&key);
        }
    }

    // Closes a job after its last operation, or as soon as it has no units.
    fn close_job(&mut self, now: SchedTime, id: JobId) -> Result<(), SimError> {
        let job = &self.world.jobs()[&id];
        let good = if self.random.is_some_and(|random| random.has_scrap()) {
            job.units()
        } else if !job.reduced
            && job.start_qty == job.planned_start_qty
            && let Some(good) = job.operations.last().and_then(|op| op.opening?.receipt)
        {
            good
        } else {
            qty::good_output(
                job.units(),
                Decimal::ONE,
                Decimal::ONE,
                self.whole_items.contains(&job.node.item_id),
            )?
        };
        let usable_at = self.ready_after(now, &job.node)?;
        self.forget_places(id);
        let done = self
            .observer
            .finish_job(&mut self.world, id, good, usable_at)?;
        self.orders.closed(SupplyKey::Job(id), now);
        // Cancellation removes the job without passing through completion.
        if self.release.keep_bookings
            && let Some(bookings) = done.booked
        {
            self.world
                .finished_bookings
                .extend(bookings.into_iter().filter(|op| !op.days.is_empty()));
        }
        if good > Decimal::ZERO {
            self.goods_usable(usable_at, SupplyKey::Job(id));
        }
        Ok(())
    }

    // Operations without work start at their scheduled start or later, in any number.
    fn start_without_station(&mut self, now: SchedTime) -> Result<(), SimError> {
        let queue = self.world.without_station();
        let due = queue.partition_point(|entry| entry.start_at <= now);
        let next = queue.get(due).map(|entry| entry.start_at);
        let entries: Vec<_> = queue.iter().take(due).copied().collect();
        if let Some(at) = next {
            self.wake(at, Check::Start(Place::NoStation));
        }
        for entry in entries {
            self.try_start(now, entry, Place::NoStation)?;
        }
        Ok(())
    }

    /// Starts the first operation in the line of an idle station, if it can start.
    fn start_next(&mut self, now: SchedTime, index: usize) -> Result<(), SimError> {
        let place = Place::Station(index);
        let station = &self.world.stations()[self.stations[index].id];
        if station.running.is_some() || station.down_until.is_some() {
            return Ok(());
        }
        let Some(first) = station.queue.front().copied() else {
            return Ok(());
        };
        let early = station.ended_early;
        if now >= first.start_at {
            if !self.try_start(now, first, place)? {
                self.overdue.insert(index);
            }
            return Ok(());
        }
        self.wake(first.start_at, Check::Start(place));
        // The operation before it ended early, so this one can use the time.
        if early && self.may_start_early(now, first, place) {
            self.try_start(now, first, place)?;
        }
        Ok(())
    }

    /// Lets one station take a later operation, because the first one is due and cannot start.
    fn start_another(&mut self, now: SchedTime) -> Result<bool, SimError> {
        while let Some(index) = self.overdue.pop_first() {
            let place = Place::Station(index);
            let station = &self.world.stations()[self.stations[index].id];
            // Work of zero length can have made room for another first operation.
            let due = |first: &QueuedOperation| first.start_at <= now;
            if station.running.is_some() || !station.queue.front().is_some_and(due) {
                continue;
            }
            let later: Vec<_> = station.queue.iter().skip(1).copied().collect();
            for entry in later {
                if (now >= entry.start_at || self.may_start_early(now, entry, place))
                    && self.try_start(now, entry, place)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn may_start_early(&mut self, now: SchedTime, entry: QueuedOperation, place: Place) -> bool {
        let bound = match entry.work {
            WorkRef::Planned(id) => self.earliest_starts.get(&id).copied(),
            WorkRef::Job(_) => None,
        };
        match bound.filter(|at| *at > now) {
            Some(at) => {
                self.wake(at, Check::Start(place));
                false
            }
            None => true,
        }
    }

    /// Starts an operation if its predecessor, its parts and its shift allow it.
    ///
    /// The caller has checked the scheduled start. If the answer is false,
    /// the event that can change it wakes this place up.
    ///
    /// Without a start, the job keeps its units, its parts and its scrap. Only two things can
    /// be new: a planned lot can be a job, and a job without enough parts for its real use can
    /// have a higher need, so that MRP orders the rest.
    fn try_start(
        &mut self,
        now: SchedTime,
        entry: QueuedOperation,
        place: Place,
    ) -> Result<bool, SimError> {
        let (work, operation) = (entry.work, entry.operation);
        if let WorkRef::Planned(id) = work
            && self
                .world
                .lots()
                .get(&id)
                .is_none_or(|lot| self.release.applies(lot))
        {
            return Ok(false);
        }
        let check = Check::Start(place);
        // Another start of this second can have canceled the job.
        if let WorkRef::Job(id) = work
            && !self.world.jobs().contains_key(&id)
        {
            return Ok(false);
        }
        let previous_at = match self.after_predecessor(work, operation)? {
            Some(at) if at > now => {
                self.wake(at, check);
                return Ok(false);
            }
            Some(at) => at,
            None => return Ok(false),
        };
        // With variable consumption the real requirement can be smaller
        // than the planned one. Check it when the operation tries to start.
        let actual =
            self.world.assignments().shared() && self.random.is_some_and(|r| r.parts.is_some());
        if !actual && !self.has_parts(work, operation, check)? {
            return Ok(false);
        }
        let early = now < entry.start_at && self.world.assignments().shared();
        if early && !actual {
            let parts = self.world.parts(work, operation, self.scope);
            if !self.free_for(parts.clone(), entry.start_at, Some(work))? {
                self.wake(entry.start_at, check);
                self.wait_for_units(&parts, check);
                return Ok(false);
            }
        }
        let (revision, all) = match work {
            WorkRef::Job(id) => {
                let job = &self.world.jobs()[&id];
                (job.bom_revision_id.clone(), job.units())
            }
            WorkRef::Planned(id) => {
                let lot = &self.world.lots()[&id];
                let revision = lot.bom_revision_id.clone();
                let revision = revision.ok_or_else(|| {
                    error::invalid_plan(format!("{id:?} has work but no BOM revision"))
                })?;
                (revision, lot.start_qty)
            }
        };
        let mut step = self.step(&revision, operation)?.clone();
        if let WorkRef::Job(id) = work {
            let route = self.routes[revision.0.as_str()];
            step.clone_from(&job_route(route, &self.world.jobs()[&id])[operation]);
        }
        let planned_loss = !self.random.is_some_and(|r| r.has_scrap());
        let open = |jobs: &BTreeMap<JobId, Job>, units| match work {
            WorkRef::Job(id) => {
                let job = &jobs[&id];
                let step = &job.operations[operation];
                if !job.reduced
                    && job.start_qty == job.planned_start_qty
                    && planned_loss
                    && units == all
                    && let Some(opening) = step.opening
                {
                    opening.open
                } else {
                    step.open_units(units)
                }
            }
            WorkRef::Planned(_) => units,
        };
        step.remaining_qty = open(self.world.jobs(), all);
        let mut run = match place {
            Place::NoStation => None,
            Place::Station(index) => {
                let station = &self.stations[index];
                let name = format!("{work:?}");
                let run_s = run_s(&name, &step, station.efficiency)?;
                let Some(run) = self.fit(now, index, &step, run_s) else {
                    return Ok(false);
                };
                Some(run)
            }
        };

        // The operation tries to start, so its order is real from now on.
        let id = match work {
            WorkRef::Job(id) => id,
            WorkRef::Planned(lot) => self.create_job(now, lot)?,
        };
        let Some(units) = self.units_with_parts(id, operation, all, check)? else {
            return Ok(false);
        };
        if early && let Some(used) = self.used(id, operation, units)? {
            let parts: Vec<_> = used
                .into_iter()
                .map(|(line, qty)| (NeedKey::JobLine(id, line), qty))
                .collect();
            if !self.free_for(parts.clone(), entry.start_at, Some(WorkRef::Job(id)))? {
                self.wake(entry.start_at, check);
                self.wait_for_units(&parts, check);
                return Ok(false);
            }
        }
        let mut normal_s = 0;
        if let (Some(planned), Place::Station(index)) = (&run, place) {
            let mut run_s = planned.run_s;
            if units < all {
                step.remaining_qty = open(self.world.jobs(), units);
                let name = format!("{id:?}");
                run_s = sched_core::run_s(&name, &step, self.stations[index].efficiency)?;
            }
            normal_s = run_s;
            // Without random times, the planned work stays.
            run = match self.random {
                Some(random) => self.random_run(now, index, id, step.clone(), run_s, random)?,
                None if units < all => self.fit(now, index, &step, run_s),
                None => run,
            };
            if run.is_none() {
                return Ok(false);
            }
        }

        // The work begins now.
        if units < all {
            let effects =
                self.world
                    .reduce(id, units, &needs_of(self.planner, self.whole_items))?;
            self.follow_loss(now, effects)?;
        }
        for (line, used) in self.used(id, operation, units)?.unwrap_or_default() {
            if let Some(node) = self.world.change_need(id, line, used)? {
                self.more_units(&node);
            }
        }
        let run = run.unwrap_or(OperationRun {
            station: None,
            start_at: now,
            end_at: now,
            setup_s: 0,
            run_s: 0,
            standard_run_s: 0,
            segments: Vec::new(),
        });
        let parts = self.world.parts(WorkRef::Job(id), operation, self.scope);
        let part = self.waits.take(&self.world, &parts)?;
        let previous_at = (operation > 0).then_some(previous_at);
        self.record_start((id, operation), previous_at, part, (&step, normal_s), &run);
        self.observer
            .take_parts(&mut self.world, id, operation, self.scope)?;
        self.events
            .insert((run.end_at, Event::OperationEnds(id, operation)));
        self.observer
            .start_operation(&mut self.world, id, operation, run)?;
        Ok(true)
    }

    // Records when each condition of a start became true.
    fn record_start(
        &mut self,
        (id, operation): (JobId, usize),
        previous_at: Option<SchedTime>,
        part: Option<Goods>,
        (step, normal_s): (&SchedOperation, u64),
        run: &OperationRun,
    ) {
        let started_at = run.start_at;
        let Some(job) = self.waits.jobs.get_mut(&id) else {
            unreachable!("{id:?} has no record")
        };
        let part_at = part.as_ref().map(|part| part.usable_at);
        let ready_at = Some(job.released_at).max(previous_at).max(part_at);
        let ready_at = ready_at.map_or(started_at, |at| at.min(started_at));
        let station = run.station.as_ref();
        let station = station.and_then(|id| self.station_numbers.get(id));
        let begin_at = |at| {
            let station = &self.stations[*station?];
            begin(station.id, station.calendar, step, normal_s, at)
        };
        job.operations.push(OperationRecord {
            operation,
            station: run.station.clone(),
            previous_at,
            part,
            released_at: job.released_at,
            open_at: begin_at(ready_at).map_or(ready_at, |run| run.start_at.min(started_at)),
            started_at,
            normal_end_at: begin_at(started_at).map_or(run.end_at, |run| run.end_at),
            end_without_stop_at: run.end_at,
            ended_at: None,
            units: step.remaining_qty,
            normal_s,
            setup_s: run.setup_s,
        });
    }

    // Records what the open orders and the due sales wait for at the end of the trial.
    fn record_open_work(&mut self, now: SchedTime) -> Result<(), SimError> {
        let world = &self.world;
        let assignments = world.assignments();
        let wait = |reason, since| OpenWait {
            reason,
            part: None,
            order: None,
            since,
            station: None,
        };
        let part = |needs: &[_], since| {
            missing_part(world, needs).map(|(node, order)| OpenWait {
                part: Some(node),
                order,
                ..wait(WaitReason::Part, since)
            })
        };
        let mut open = BTreeMap::new();
        for (id, job) in world.jobs() {
            let Some(next) = job.first_waiting() else {
                continue;
            };
            let work = WorkRef::Job(*id);
            let released_at = self.waits.jobs[id].released_at;
            let previous_at = self.after_predecessor(work, next)?;
            let since = previous_at.map_or(now, |at| at.max(released_at));
            let parts = world.parts(work, next, self.scope);
            let mut found = match part(&parts, since) {
                Some(found) => found,
                None if previous_at.is_some_and(|at| at <= now) => {
                    let last = self.waits.newest(world, &parts)?;
                    let since = last.map_or(since, |goods| goods.usable_at.max(since));
                    wait(WaitReason::Station, since)
                }
                None => wait(WaitReason::PreviousOperation, since),
            };
            if let Some(Place::Station(index)) = self.places.get(&(work, next)) {
                found.station = Some((self.stations[*index].id.clone(), next));
            }
            open.insert(Waiting::Job(*id), found);
        }
        let mut sources = BTreeMap::new();
        let ready = world.lots().values();
        for lot in ready.filter(|lot| !self.release.applies(lot)) {
            let Some(released_at) = self.waits.allowed_since(lot.id) else {
                continue;
            };
            let work = WorkRef::Planned(lot.id);
            let parts = world.parts(work, 0, self.scope);
            // Before the planned start, a missing part is no wait.
            let planned_at = self.clock.midnight(lot.release_date);
            let found = if let Some(found) = part(&parts, released_at.max(planned_at)) {
                Some(found).filter(|found| found.since < now)
            } else if let Some(Place::Station(index)) = self.places.get(&(work, 0)) {
                let last = self.waits.newest(world, &parts)?;
                let since = last.map_or(released_at, |goods| goods.usable_at.max(released_at));
                Some(OpenWait {
                    station: Some((self.stations[*index].id.clone(), 0)),
                    ..wait(WaitReason::Station, since)
                })
            } else {
                None
            };
            if let Some(found) = found {
                open.insert(Waiting::Lot(lot.id), found);
                sources.insert(lot.id, lot.item_source_id.clone());
            }
        }
        for (id, row) in world.ordered() {
            let since = self.clock.midnight(row.release_date);
            let found = part(&assignments.of_transfer(*id), since);
            let found = found.unwrap_or_else(|| wait(WaitReason::ReleaseDate, since));
            open.insert(Waiting::Transfer(*id), found);
        }
        let today = self.clock.date_at(now)?;
        for (index, sale) in world.sales().iter().enumerate() {
            if sale.shipped_at.is_none() && sale.order.need_date < today {
                let id = SaleId(index);
                let since = self.clock.midnight(sale.order.need_date);
                // Without a missing part, no plan knows the sale.
                let found = part(&assignments.of_sale(id), since);
                let found = found.unwrap_or_else(|| wait(WaitReason::ReleaseDate, since));
                open.insert(Waiting::Sale(id), found);
            }
        }
        self.waits.open = open;
        self.waits.lots = sources;
        Ok(())
    }

    // The real work of an operation, if it can begin now.
    fn random_run(
        &mut self,
        now: SchedTime,
        index: usize,
        id: JobId,
        mut step: SchedOperation,
        mut run_s: u64,
        random: &RandomEvents,
    ) -> Result<Option<OperationRun>, SimError> {
        let job = &self.world.jobs()[&id];
        let line = step.line_number;
        let standard_run_s = run_s;
        let too_long = || error::arithmetic_overflow("number of seconds");
        if let Some(range) = random.setup {
            let key = self.order_key(&job.node, job.count)?;
            let factor = events::setup_factor(random.trial, key, line, range);
            step.base_setup_s = factor.seconds(step.base_setup_s).ok_or_else(too_long)?;
        }
        #[cfg(feature = "test-util")]
        if let Some(item) = &random.early_job
            && job.count == 1
            && self.order_key(&job.node, job.count)?.item == item
        {
            run_s /= 2;
        }
        if let Some(range) = random.run {
            let key = self.order_key(&job.node, job.count)?;
            let factor = events::run_factor(random.trial, key, line, range);
            run_s = factor.seconds(run_s).ok_or_else(too_long)?;
        }
        let station = &self.stations[index];
        let end_at = self.clock.end_at();
        let real = begin_random(station.id, station.calendar, end_at, &step, run_s, now);
        let real = real.ok_or_else(|| {
            error::outside_clock(format!("the end of the work on station {}", station.key))
        })?;
        let real = OperationRun {
            standard_run_s,
            ..real
        };
        Ok(self.now_or_later(now, index, real))
    }

    // Units that can start with their real use of parts. Nothing means that the job waits.
    //
    // Fewer units are always a whole number, also for an item in kilograms. The new job for
    // the rest can miss parts again, and it would become smaller without end.
    //
    // A job whose parts are not enough for one unit waits too, for each policy. A new job in
    // its place would have the same small number of parts, and it could never start.
    fn units_with_parts(
        &mut self,
        id: JobId,
        operation: usize,
        all: Decimal,
        check: Check,
    ) -> Result<Option<Decimal>, SimError> {
        let Some(used) = self.used(id, operation, all)? else {
            return Ok(Some(all));
        };
        if self.world.covers(id, &used)? {
            return Ok(Some(all));
        }
        if self.short_production
            && self
                .world
                .has_parts(WorkRef::Job(id), operation, self.scope)?
        {
            let units = largest_units(all, true, |units| {
                let used = self.used(id, operation, units)?;
                self.world.covers(id, &used.unwrap_or_default())
            })?;
            if units > Decimal::ZERO {
                return Ok(Some(units));
            }
        }
        for (line, units) in used {
            if units > self.world.jobs()[&id].lines[line].needed {
                self.world.set_needed(id, line, units)?;
            }
        }
        let needs = self.world.parts(WorkRef::Job(id), operation, self.scope);
        self.wait_for_units(&needs, check);
        Ok(None)
    }

    // First instant after the operation before this one, with its passive times.
    fn after_predecessor(
        &self,
        work: WorkRef,
        operation: usize,
    ) -> Result<Option<SchedTime>, SimError> {
        let Some(before) = operation.checked_sub(1) else {
            return Ok(Some(SchedTime(i64::MIN)));
        };
        let WorkRef::Job(id) = work else {
            return Ok(None);
        };
        let job = &self.world.jobs()[&id];
        let OperationStatus::Done(run) = &job.operations[before].status else {
            return Ok(None);
        };
        self.step(&job.bom_revision_id, operation)?;
        let route = self.routes[job.bom_revision_id.0.as_str()];
        lag_s(&job_route(route, job), operation)
            .and_then(|lag| run.end_at.0.checked_add_unsigned(lag))
            .map(|at| Some(SchedTime(at)))
            .ok_or_else(|| error::outside_clock(format!("operation {operation} of {id:?}")))
    }

    fn has_parts(
        &mut self,
        work: WorkRef,
        operation: usize,
        check: Check,
    ) -> Result<bool, SimError> {
        let ready = self.world.has_parts(work, operation, self.scope)?;
        if !ready {
            let needs = self.world.parts(work, operation, self.scope);
            self.wait_for_units(&needs, check);
        }
        Ok(ready)
    }

    // The work must begin now. Otherwise the station tries again when its shift allows it.
    fn fit(
        &mut self,
        now: SchedTime,
        index: usize,
        step: &SchedOperation,
        run_s: u64,
    ) -> Option<OperationRun> {
        let station = &self.stations[index];
        let run = begin(station.id, station.calendar, step, run_s, now)?;
        self.now_or_later(now, index, run)
    }

    fn now_or_later(
        &mut self,
        now: SchedTime,
        index: usize,
        run: OperationRun,
    ) -> Option<OperationRun> {
        if run.start_at > now {
            self.wake(run.start_at, Check::Start(Place::Station(index)));
            return None;
        }
        Some(run)
    }

    fn create_job(&mut self, now: SchedTime, lot: PlannedOrderId) -> Result<JobId, SimError> {
        let released_at = self.waits.release(lot, now);
        let delay = self.world.lots().get(&lot);
        let delay = delay.and_then(|lot| lot.capacity_delay.clone());
        let id = self.observer.create_job(&mut self.world, lot)?;
        self.world.copy_yields(id, self.planner)?;
        self.waits.add_job(&self.world, id, released_at, delay);
        let today = self.clock.date_at(now)?;
        let row = &self.world.jobs()[&id];
        self.orders.add(
            SupplyKey::Job(id),
            &row.node,
            Some(today),
            row.receipt_date,
            row.quantity,
        );
        for operation in 0..self.world.jobs()[&id].operations.len() {
            if let Some(place) = self.places.remove(&(WorkRef::Planned(lot), operation)) {
                self.places.insert((WorkRef::Job(id), operation), place);
            }
        }
        Ok(id)
    }

    // Real use of the parts that an operation takes for some units: position and units. It
    // changes nothing, and each call gives the same numbers. More units never use fewer
    // parts. Absent means that the use is not random, so the job takes its planned need.
    fn used(
        &self,
        id: JobId,
        operation: usize,
        units: Decimal,
    ) -> Result<Option<Vec<(usize, Decimal)>>, SimError> {
        let Some((trial, range)) = self.random.and_then(|r| Some((r.trial, r.parts?))) else {
            return Ok(None);
        };
        let job = &self.world.jobs()[&id];
        let order = self.order_key(&job.node, job.count)?;
        let mut parts = Vec::new();
        for (key, _) in self.world.parts(WorkRef::Job(id), operation, self.scope) {
            let NeedKey::JobLine(_, index) = key else {
                continue;
            };
            let line = &job.lines[index];
            let part = match line.factors {
                Some(part) => part,
                None => self.planner.part_use(&job.item_source_id, &line.path)?,
            };
            let whole = self.whole_items.contains(&line.node.item_id);
            let used = if self.is_made(&line.node) {
                // The loss of a made part is its own scrap, so its use has no change.
                let part = PartUse {
                    yield_factor: Decimal::ONE,
                    ..part
                };
                part.need(units, whole)?
            } else {
                let path: Vec<_> = line.path.iter().map(|key| &**key).collect();
                let units = units.checked_mul(part.numerator);
                let used = units.and_then(|units| {
                    events::used_units(trial, order, &path, range, units, part.denominator, whole)
                });
                used.ok_or_else(|| error::arithmetic_overflow("number of used parts"))?
            };
            // The parts from before the start are in this number.
            parts.push((index, (used - line.before).max(Decimal::ZERO)));
        }
        Ok(Some(parts))
    }

    fn is_made(&self, node: &PoolNodeKey) -> bool {
        self.made_items.contains(&NodeKey {
            item_id: node.item_id.clone(),
            site_location_id: node.site_location_id.clone(),
        })
    }

    fn order_key(&self, node: &PoolNodeKey, number: u32) -> Result<OrderKey<'a>, SimError> {
        Ok(OrderKey {
            item: name_of(&self.names.items, &node.item_id)?,
            site: name_of(&self.names.sites, &node.site_location_id)?,
            number,
        })
    }
}

/// The needs of smaller orders with the numbers of the planner.
struct Needs<'a, P> {
    planner: &'a P,
    whole_items: &'a BTreeSet<ExtKey>,
}

fn needs_of<'a, P>(planner: &'a P, whole_items: &'a BTreeSet<ExtKey>) -> Needs<'a, P> {
    Needs {
        planner,
        whole_items,
    }
}

impl<P: Planner> PartNeeds for Needs<'_, P> {
    fn need(
        &self,
        source: &ExtKey,
        path: &[Arc<str>],
        part: &PoolNodeKey,
        units: Decimal,
    ) -> Result<Decimal, SimError> {
        let whole = self.whole_items.contains(&part.item_id);
        self.planner.part_use(source, path)?.need(units, whole)
    }

    fn is_whole(&self, item: &ExtKey) -> bool {
        self.whole_items.contains(item)
    }
}

fn name_of<'a>(names: &'a BTreeMap<ExtKey, String>, id: &ExtKey) -> Result<&'a str, SimError> {
    names
        .get(id)
        .map(String::as_str)
        .ok_or_else(|| error::invalid_start(format!("{} has no business key", id.0)))
}

fn no_working_day(site: &ExtKey) -> SimError {
    error::outside_clock(format!("the next working day of site {}", site.0))
}

// Stations of the factory by durable key, with their calendars and stops.
fn stations<'a>(
    schedule: &'a StaticSchedule,
    world: &World,
    events: Option<&RandomEvents>,
) -> Result<Vec<StationData<'a>>, SimError> {
    let calendars: BTreeMap<_, _> = schedule
        .calendars
        .iter()
        .map(|calendar| (&calendar.calendar_id, calendar.intervals.as_slice()))
        .collect();
    let mut stations = Vec::with_capacity(world.stations().len());
    for resource in &schedule.resources {
        if !world.stations().contains_key(&resource.id) {
            continue;
        }
        let calendar = calendars.get(&resource.calendar_id).copied();
        let calendar = calendar.ok_or_else(|| {
            error::invalid_start(format!("station {} has no calendar", resource.durable_key))
        })?;
        let key = resource.durable_key.as_str();
        stations.push(StationData {
            id: &resource.id,
            key,
            calendar,
            efficiency: resource.efficiency_factor,
            stops: events
                .and_then(|e| Some((e.trial, e.stops?)))
                .map(|(trial, stops)| StationStopList::new(trial, key, stops, calendar)),
            stop: None,
        });
    }
    if stations.len() != world.stations().len() {
        return Err(error::invalid_start("a station has no resource data"));
    }
    stations.sort_unstable_by_key(|station| station.key);
    Ok(stations)
}

fn pop_at<T: Copy + Ord>(
    events: &mut BTreeSet<(SchedTime, T)>,
    now: SchedTime,
) -> Option<(SchedTime, T)> {
    has_at(events, now).then(|| events.pop_first()).flatten()
}

// Nothing may lie before the present second, because then it would never happen.
fn has_at<T: Copy + Ord>(events: &BTreeSet<(SchedTime, T)>, now: SchedTime) -> bool {
    let first = events.first().map(|(at, _)| *at);
    assert!(
        first.is_none_or(|at| at >= now),
        "an event at {first:?} was missed at {now:?}"
    );
    first == Some(now)
}
