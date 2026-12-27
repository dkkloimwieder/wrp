//! One description of a small plant for the simulation and for a database.
//!
//! [PlantSpec::inputs] gives the start data of a simulation. The database tests
//! write the same description with the same identifiers. A test reads the start
//! data back from the database and compares both.
//!
//! In cases A to D, one lot fills a shift or half of it, and every route has one
//! operation. So the scheduler can always do the work on the days that MRP booked,
//! and no operation runs at midnight. The scheduler of the database does not know
//! running work.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, Days, NaiveDate};
use mrp_core::horizon::calculation_horizon;
use mrp_core::{
    BomComponentLine, BomRevisionDef, CalendarDef, CapacityDay, CapacityInput, CapacityOperation,
    DemandOccurrence, DemandRef, ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, NodeKey,
    OpeningStock, PlanningMethod, PlanningSnapshot, PoolNodeKey, SafetyStockPolicy, SiteDef,
    SourceType, WorkCenterCapacity,
};
use rust_decimal::Decimal;
use sched_core::{
    AssignmentPolicy, LocalDay, MaterialStatus, PreExpandedCalendar, RequirementPhase, Resource,
    ResourceRequirement, ResourceSelector, ResourceType, RunDuration, SchedOperation, SchedTime,
    SiteDayTable, SiteWorkingDay, StaticSchedule, TimeInterval,
};

use super::{DAY_S, date, midnight, settings};
use crate::SimError;
use crate::assign::{RouteLine, Routes};
use crate::calendar::{ClockDay, SimClock};
use crate::engine::Names;
use crate::input::{FactoryData, PlanningInputs, SalesDetails};
use crate::settings::{CombineDays, RunSettings};

const HOUR_S: i64 = 3_600;

/// Table that holds a row of the plant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    /// The only subsidiary.
    Subsidiary = 1,
    /// Site by position.
    Site,
    /// Working calendar of a site.
    Calendar,
    /// Item by position in [PlantSpec::item_names].
    Item,
    /// Source of a [Good] by position.
    Source,
    /// BOM of a good.
    Bom,
    /// BOM revision of a good.
    Revision,
    /// Operation of a good, see [part_of].
    Operation,
    /// Part of a good, see [part_of].
    Line,
    /// Work center of a station.
    WorkCenter,
    /// Resource of a station.
    Resource,
    /// The only shift calendar.
    Shift,
    /// The common demand pool.
    Pool,
    /// The only vendor.
    Vendor,
    /// Order of a sale.
    SalesOrder,
    /// Line of a sale.
    SalesLine,
}

/// Returns the identifier of a row in the simulation and in the database.
pub fn id(row: Row, position: usize) -> String {
    format!("{:08x}-0000-7000-8000-{position:012x}", row as u32)
}

/// Returns the position of an operation or a part from the positions of the good and of the row in it.
pub fn part_of(good: usize, row: usize) -> usize {
    good * 100 + row
}

/// Returns the number of the order of a sale, which is also the sort key of the sale.
pub fn sales_order_number(sale: usize) -> String {
    format!("SO-{:02}", sale + 1)
}

/// A station with its own work center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Station {
    /// Business number.
    pub name: String,
    /// Position of the site.
    pub site: usize,
}

/// One operation of a route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Position of the station.
    pub station: usize,
    /// Units for each hour.
    pub rate: Decimal,
}

/// One part of a route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// Item number of the part.
    pub item: String,
    /// Units for one unit of the product, without the allowance.
    pub quantity: Decimal,
    /// Scrap allowance as a rate. The planner adds it to each need.
    pub allowance: Decimal,
    /// Position of the operation that uses the part.
    pub step: usize,
}

/// How a site gets an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Supply {
    /// From the vendor.
    Buy,
    /// With a route.
    Make {
        /// Operations in their order.
        steps: Vec<Step>,
        /// Parts in their order.
        parts: Vec<Part>,
    },
    /// From another site.
    Transfer {
        /// Position of the site that sends the goods.
        from: usize,
    },
}

/// An item at a site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Good {
    /// Item number.
    pub item: String,
    /// Position of the site.
    pub site: usize,
    /// Its only source.
    pub supply: Supply,
    /// Lead time. The planner uses it for a purchase and a transfer.
    pub lead_days: u32,
    /// Units of each order, or absent for any number.
    pub lot: Option<u32>,
    /// Good units for each 100 units that start.
    pub yield_pct: u32,
    /// Units in stock at the start.
    pub stock: u32,
    /// Units to keep in stock.
    pub safety_stock: u32,
}

/// One sales order with one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaleSpec {
    /// Position of the good.
    pub good: usize,
    /// Units.
    pub quantity: u32,
    /// Need date as a day of the run.
    pub day: u32,
}

/// Description of a plant.
///
/// Every site works on the same weekdays, and every station has the same shift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlantSpec {
    /// Name of the case.
    pub name: String,
    /// Days of the run.
    pub days: u32,
    /// Working days, with Monday in bit zero.
    pub workday_mask: u8,
    /// First and last hour of the shift.
    pub shift: (u32, u32),
    /// Setting for the grouping of the needs of made items.
    pub combine_days: u32,
    /// Business numbers of the sites.
    pub sites: Vec<String>,
    /// Stations of all sites.
    pub stations: Vec<Station>,
    /// Items at their sites.
    pub goods: Vec<Good>,
    /// Sales in the order of their numbers.
    pub sales: Vec<SaleSpec>,
    /// Whether each quantity of every item is a whole number of base units.
    pub whole_units: bool,
}

/// Start data of a simulation of a plant with one policy.
#[derive(Debug, Clone)]
pub struct PlantInputs {
    /// The factory.
    pub factory: FactoryData,
    /// Inputs of the planner.
    pub inputs: PlanningInputs,
    /// Calculation horizon of each planning day.
    pub horizons: BTreeMap<NaiveDate, NaiveDate>,
    /// Settings with a value in every field.
    pub settings: RunSettings,
}

fn key(row: Row, position: usize) -> ExtKey {
    ExtKey(id(row, position))
}

fn sched_key(row: Row, position: usize) -> sched_core::ExtKey {
    sched_core::ExtKey(id(row, position))
}

#[expect(clippy::expect_used, reason = "a fixture stops the test")]
fn position<T>(rows: &[T], what: &str, matches: impl Fn(&T) -> bool) -> usize {
    rows.iter().position(matches).expect(what)
}

impl PlantSpec {
    /// Starts a plant with one site, a shift of eight hours and work on every day.
    ///
    /// All its items have whole units.
    pub fn new(name: &str, days: u32) -> Self {
        Self {
            name: name.to_owned(),
            days,
            workday_mask: 0b111_1111,
            shift: (6, 14),
            combine_days: 1,
            sites: vec!["main".to_owned()],
            stations: Vec::new(),
            goods: Vec::new(),
            sales: Vec::new(),
            whole_units: true,
        }
    }

    fn site_of(&self, name: &str) -> usize {
        position(&self.sites, "the site must exist", |site| site == name)
    }

    /// Adds a station to a site.
    pub fn station(&mut self, name: &str, site: &str) {
        let site = self.site_of(site);
        self.stations.push(Station {
            name: name.to_owned(),
            site,
        });
    }

    fn good(&mut self, item: &str, site: usize, supply: Supply, lead_days: u32, lot: Option<u32>) {
        self.goods.push(Good {
            item: item.to_owned(),
            site,
            supply,
            lead_days,
            lot,
            yield_pct: 100,
            stock: 0,
            safety_stock: 0,
        });
    }

    /// Adds a bought item to a site.
    pub fn buy(&mut self, item: &str, site: &str, lead_days: u32) {
        let site = self.site_of(site);
        self.good(item, site, Supply::Buy, lead_days, None);
    }

    /// Adds an item that comes from another site.
    pub fn transfer(&mut self, item: &str, site: &str, from: &str, transit_days: u32) {
        let (site, from) = (self.site_of(site), self.site_of(from));
        self.good(item, site, Supply::Transfer { from }, transit_days, None);
    }

    /// Adds a made item. Every order has exactly `lot` units.
    ///
    /// Give the station and the hours of one lot for each operation, and the item, the
    /// units for one product and the position of the operation for each part.
    pub fn make(
        &mut self,
        item: &str,
        site: &str,
        lot: u32,
        steps: &[(&str, u32)],
        parts: &[(&str, u32, usize)],
    ) {
        let steps = steps.iter().map(|&(name, hours)| Step {
            station: position(&self.stations, "the station must exist", |s| s.name == name),
            rate: Decimal::from(lot) / Decimal::from(hours),
        });
        let parts = parts.iter().map(|&(item, quantity, step)| Part {
            item: item.to_owned(),
            quantity: quantity.into(),
            allowance: Decimal::ZERO,
            step,
        });
        let supply = Supply::Make {
            steps: steps.collect(),
            parts: parts.collect(),
        };
        let site = self.site_of(site);
        self.good(item, site, supply, 1, Some(lot));
    }

    /// Lets each order of a made item have any number of units, with this planned yield.
    ///
    /// # Panics
    ///
    /// Panics if the first site does not have the item.
    pub fn free_lots(&mut self, item: &str, yield_pct: u32) {
        let good = self.good_at(item, 0);
        let good = &mut self.goods[good];
        (good.lot, good.yield_pct) = (None, yield_pct);
    }

    /// Changes the units and the scrap allowance of a part of an item at the first site.
    ///
    /// # Panics
    ///
    /// Panics if the item does not use the part.
    pub fn part_need(&mut self, item: &str, part: &str, quantity: Decimal, allowance: Decimal) {
        let good = self.good_at(item, 0);
        let parts = match &mut self.goods[good].supply {
            Supply::Make { parts, .. } => parts.as_mut_slice(),
            Supply::Buy | Supply::Transfer { .. } => &mut [],
        };
        let row = position(parts, "the item must use the part", |row| row.item == part);
        (parts[row].quantity, parts[row].allowance) = (quantity, allowance);
    }

    /// Adds a sale from the first site.
    pub fn sale(&mut self, item: &str, quantity: u32, day: u32) {
        let good = self.good_at(item, 0);
        self.sales.push(SaleSpec {
            good,
            quantity,
            day,
        });
    }

    /// Returns the position of an item at a site.
    ///
    /// # Panics
    ///
    /// Panics if the site does not have the item.
    pub fn good_at(&self, item: &str, site: usize) -> usize {
        position(&self.goods, "the item must exist", |good| {
            good.item == item && good.site == site
        })
    }

    /// Returns each item number once, in the order of the description.
    pub fn item_names(&self) -> Vec<&str> {
        let mut names = Vec::new();
        for good in &self.goods {
            if !names.contains(&good.item.as_str()) {
                names.push(good.item.as_str());
            }
        }
        names
    }

    /// Returns the position of an item number in [Self::item_names].
    ///
    /// # Panics
    ///
    /// Panics if the plant does not have the item.
    pub fn item(&self, name: &str) -> usize {
        position(&self.item_names(), "the item must exist", |item| {
            *item == name
        })
    }

    /// Returns the name of each sales line by its identifier.
    pub fn sale_names(&self) -> BTreeMap<String, String> {
        let sales = 0..self.sales.len();
        sales
            .map(|n| (id(Row::SalesLine, n), format!("sale {}", n + 1)))
            .collect()
    }

    /// Returns the number of the operation of a good, which is also its sort key.
    pub fn operation_number(&self, good: usize, step: usize) -> String {
        let good = &self.goods[good];
        let site = &self.sites[good.site];
        format!("{}-{site}-{}", good.item, (step + 1) * 10)
    }

    /// Whether the plant works on a day of the run.
    pub fn works(&self, day: u32) -> bool {
        let weekday = date(day).weekday().num_days_from_monday();
        self.workday_mask & (1 << weekday) != 0
    }

    /// Returns the settings of a run with one policy and a value in every field.
    pub fn settings(&self) -> RunSettings {
        let mut settings = settings(self.days, &["base"]);
        for policy in &mut settings.policies {
            // Every plan sees all sales, so no sale comes in later.
            policy.display_horizon_days = self.days;
            policy.combine_days = Some(CombineDays::Days(self.combine_days));
            policy.plan_capacity = Some(true);
            policy.capacity_limit_pct = Some(Decimal::ONE_HUNDRED);
            policy.capacity_buffer_days = Some(0);
        }
        settings
    }

    /// Builds the start data of a simulation of this plant.
    ///
    /// # Errors
    ///
    /// Returns the errors of the planner for a description that it refuses.
    pub fn inputs(&self) -> Result<PlantInputs, SimError> {
        let settings = self.settings();
        let mut snapshot = self.snapshot();
        let display = Days::new(self.days.into());
        let mut horizons = BTreeMap::new();
        for day in settings.replan_dates(&settings.policies[0]) {
            horizons.insert(day, calculation_horizon(&snapshot, day, day + display)?);
        }
        let last = horizons.values().copied().max().unwrap_or(date(self.days));
        snapshot.calc_horizon_date = last;
        let schedule = self.schedule(self.end_of_clock(last));
        let factory = self.factory(schedule)?;
        let stations = 0..self.stations.len();
        let stations = stations.map(|n| sched_key(Row::Resource, n)).collect();
        let inputs = PlanningInputs::new(snapshot, &SalesDetails::default(), stations)?;
        Ok(PlantInputs {
            factory,
            inputs,
            horizons,
            settings,
        })
    }

    // The start data of a database covers a year and the longest transit after the run.
    // The horizon of the last schedule is shorter, because each plan covers the run.
    fn end_of_clock(&self, last_horizon: NaiveDate) -> NaiveDate {
        let transfers = self.goods.iter().filter_map(|good| match good.supply {
            Supply::Transfer { .. } => Some(good.lead_days),
            _ => None,
        });
        let transit = transfers.max().unwrap_or(0);
        last_horizon.max(date(self.days + transit + 366)) + Days::new(1)
    }

    fn node(&self, item: &str, site: usize) -> PoolNodeKey {
        PoolNodeKey {
            item_id: key(Row::Item, self.item(item)),
            site_location_id: key(Row::Site, site),
            demand_pool_id: key(Row::Pool, 0),
        }
    }

    fn snapshot(&self) -> PlanningSnapshot {
        let sites = 0..self.sites.len();
        let goods = self.goods.iter().enumerate();
        let made = goods.clone().filter_map(|(n, good)| match &good.supply {
            Supply::Make { steps, parts } => Some((n, good, steps, parts)),
            _ => None,
        });
        let stock = self.goods.iter().filter(|good| good.stock > 0);
        let sales = self.sales.iter().enumerate();
        // The extraction sorts the policies by item and site.
        let mut policies: Vec<_> = self.goods.iter().map(|good| self.policy(good)).collect();
        policies.sort_by_key(|row| (row.item_id.clone(), row.site_location_id.clone()));
        PlanningSnapshot {
            open_order_tolerance_days: 5,
            combine_start: Default::default(),
            round_up_small_needs: false,
            max_plan_rows: None,
            capacity: Some(CapacityInput {
                work_centers: self.work_centers(),
                routes: made
                    .clone()
                    .map(|(n, _, steps, _)| {
                        let rows = steps.iter().enumerate();
                        let rows = rows.map(|(step, row)| CapacityOperation {
                            bom_operation_id: key(Row::Operation, part_of(n, step)),
                            work_center_id: key(Row::WorkCenter, row.station),
                            setup_s: Decimal::ZERO,
                            run_rate: row.rate,
                        });
                        (key(Row::Revision, n), rows.collect())
                    })
                    .collect(),
                ..CapacityInput::default()
            }),
            snapshot_date: date(0),
            display_horizon_date: date(self.days),
            calc_horizon_date: date(self.days),
            common_pool_id: key(Row::Pool, 0),
            scope_subsidiary_id: None,
            sites: sites
                .clone()
                .map(|n| SiteDef {
                    site_location_id: key(Row::Site, n),
                    subsidiary_id: key(Row::Subsidiary, 0),
                    calendar_id: key(Row::Calendar, n),
                })
                .collect(),
            calendars: sites
                .map(|n| CalendarDef {
                    id: key(Row::Calendar, n),
                    workday_mask: self.workday_mask,
                    exceptions: BTreeMap::new(),
                })
                .collect(),
            policies,
            sources: goods.map(|(n, good)| self.source(n, good)).collect(),
            boms: made
                .map(|(n, good, _, parts)| BomRevisionDef {
                    id: key(Row::Revision, n),
                    bom_id: key(Row::Bom, n),
                    site_location_id: key(Row::Site, good.site),
                    components: self.components(n, parts),
                })
                .collect(),
            opening_stock: stock
                .map(|good| OpeningStock {
                    node: self.node(&good.item, good.site),
                    free_qty: good.stock.into(),
                    expiring: BTreeMap::new(),
                    hard_inventory: BTreeMap::new(),
                })
                .collect(),
            blocked_inventory: Vec::new(),
            supplies: Vec::new(),
            demands: sales
                .map(|(n, sale)| {
                    let good = &self.goods[sale.good];
                    DemandOccurrence {
                        durable_key: format!("sale:{}/{:010}", sales_order_number(n), 1),
                        demand: DemandRef::SalesOrderLine(key(Row::SalesLine, n)),
                        node: self.node(&good.item, good.site),
                        need_date: date(sale.day),
                        quantity: sale.quantity.into(),
                        fulfilled_qty: Decimal::ZERO,
                        priority: 0,
                        enables_supply: None,
                        parent: None,
                        bom_operation_line_id: None,
                    }
                })
                .collect(),
            hard_allocations: Vec::new(),
            retained_orders: BTreeSet::new(),
        }
    }

    fn components(&self, good: usize, parts: &[Part]) -> Vec<BomComponentLine> {
        let rows = parts.iter().enumerate();
        rows.map(|(row, part)| BomComponentLine {
            durable_key: self.line_number(good, row, part),
            bom_operation_line_id: key(Row::Line, part_of(good, row)),
            component_item_id: key(Row::Item, self.item(&part.item)),
            quantity_per_unit: part.quantity,
            comp_rate: Decimal::ONE,
            scrap_allowance_rate: part.allowance,
        })
        .collect()
    }

    /// Returns the number of a part of a route, which is also its sort key.
    pub fn line_number(&self, good: usize, row: usize, part: &Part) -> String {
        format!("{}-{}", self.operation_number(good, part.step), row + 1)
    }

    fn work_centers(&self) -> BTreeMap<ExtKey, WorkCenterCapacity> {
        let open = i64::from(self.shift.1 - self.shift.0) * HOUR_S;
        let weekly = std::array::from_fn(|weekday| {
            let seconds = if self.workday_mask & (1 << weekday) == 0 {
                0
            } else {
                open
            };
            CapacityDay {
                station_s: seconds,
                bucket_s: seconds,
            }
        });
        let rows = self.stations.iter().enumerate();
        rows.map(|(n, station)| {
            let center = WorkCenterCapacity {
                number: station.name.clone(),
                unlimited: false,
                weekly,
                dates: BTreeMap::new(),
            };
            (key(Row::WorkCenter, n), center)
        })
        .collect()
    }

    // The database has the same values as defaults.
    fn policy(&self, good: &Good) -> ItemPlanningPolicy {
        ItemPlanningPolicy {
            durable_key: format!("{}\0{}", good.item, self.sites[good.site]),
            item_id: key(Row::Item, self.item(&good.item)),
            whole_units: self.whole_units,
            site_location_id: key(Row::Site, good.site),
            planning_method: PlanningMethod::Mrp,
            phantom: false,
            pool_isolated: false,
            requires_engineering_def: false,
            gr_processing_days: 0,
            lot_sizing_rule: LotSizingRule::L4l,
            fixed_order_qty: None,
            period_order_days: None,
            // The setting of a run applies only to made items.
            combine_days: match good.supply {
                Supply::Make { .. } => self.combine_days,
                _ => 1,
            },
            order_early_days: 0,
            safety_stock_qty: good.safety_stock.into(),
            safety_stock_policy: SafetyStockPolicy::Soft,
            reorder_point_qty: None,
            max_stock_qty: None,
            planning_time_fence_days: 0,
            reschedule_in_dampener_days: 0,
            reschedule_out_dampener_days: 0,
            forecast_consume_back_days: 7,
            forecast_consume_fwd_days: 7,
        }
    }

    // The extraction estimates this from the routes. MRP with capacity does not use it.
    fn days_per_unit(&self, good: &Good) -> Option<Decimal> {
        let Supply::Make { steps, .. } = &good.supply else {
            return None;
        };
        let workdays = Decimal::from(self.workday_mask.count_ones());
        let week = workdays * Decimal::from(self.shift.1 - self.shift.0) * Decimal::from(HOUR_S);
        let days = steps.iter();
        let days = days.map(|step| Decimal::from(HOUR_S) * workdays / (step.rate * week));
        Some(days.sum())
    }

    fn source(&self, n: usize, good: &Good) -> ItemSource {
        let make = matches!(good.supply, Supply::Make { .. });
        ItemSource {
            id: key(Row::Source, n),
            item_id: key(Row::Item, self.item(&good.item)),
            whole_units: self.whole_units,
            site_location_id: key(Row::Site, good.site),
            source_type: match good.supply {
                Supply::Buy => SourceType::Buy,
                Supply::Make { .. } => SourceType::Make,
                Supply::Transfer { .. } => SourceType::Transfer,
            },
            priority: 1,
            vendor_id: matches!(good.supply, Supply::Buy).then(|| key(Row::Vendor, 0)),
            vendor_calendar_id: None,
            bom_id: make.then(|| key(Row::Bom, n)),
            bom_revision_id: make.then(|| key(Row::Revision, n)),
            // The conversion rate of the stock unit.
            parent_stock_rate: make.then_some(Decimal::ONE),
            src_site_location_id: match good.supply {
                Supply::Transfer { from } => Some(key(Row::Site, from)),
                _ => None,
            },
            effective_date: None,
            expiration_date: None,
            lead_time_days: good.lead_days,
            lead_time_fixed_days: make.then_some(Decimal::ZERO),
            lead_time_per_unit_days: self.days_per_unit(good),
            yield_pct: good.yield_pct.into(),
            min_order_qty: Decimal::ZERO,
            max_order_qty: good.lot.map(Decimal::from),
            order_multiple: good.lot.map(Decimal::from),
            active: true,
        }
    }

    fn schedule(&self, end: NaiveDate) -> StaticSchedule {
        let days = end.signed_duration_since(date(0)).num_days();
        let days = u32::try_from(days).unwrap_or(0);
        let works = |days: u32| (0..days).filter(|day| self.works(*day));
        let open: Vec<u32> = works(days).collect();
        // As in the database, the tables also have the date of the end.
        let days = days + 1;
        let hour = |day: u32, hour: u32| SchedTime(midnight(day).0 + i64::from(hour) * HOUR_S);
        let working_days: Vec<_> = works(days)
            .map(|day| SiteWorkingDay {
                day_start_at: midnight(day),
                day_end_at: midnight(day + 1),
                cutoff_at: midnight(day),
            })
            .collect();
        let made = self.goods.iter().enumerate();
        let made = made.filter_map(|(n, good)| match &good.supply {
            Supply::Make { steps, .. } => {
                Some((sched_key(Row::Revision, n), self.operations(n, steps)))
            }
            _ => None,
        });
        StaticSchedule {
            calendars: vec![PreExpandedCalendar {
                calendar_id: sched_key(Row::Shift, 0),
                intervals: open
                    .iter()
                    .map(|&day| TimeInterval {
                        start_at: hour(day, self.shift.0),
                        end_at: hour(day, self.shift.1),
                    })
                    .collect(),
                weekly_open_s: self.workday_mask.count_ones()
                    * (self.shift.1 - self.shift.0)
                    * 3600,
            }],
            site_day_tables: (0..self.sites.len())
                .map(|n| SiteDayTable {
                    id: sched_key(Row::Site, n),
                    working_days: working_days.clone(),
                })
                .collect(),
            receiving_cutoffs: (0..self.sites.len())
                .map(|n| (sched_key(Row::Site, n), (0..days).map(midnight).collect()))
                .collect(),
            local_days: (0..days)
                .map(|day| LocalDay {
                    start_at: midnight(day),
                    end_at: midnight(day + 1),
                    clock_change_at: None,
                })
                .collect(),
            resources: self
                .stations
                .iter()
                .enumerate()
                .map(|(n, station)| Resource {
                    id: sched_key(Row::Resource, n),
                    durable_key: format!("{}/{}", self.sites[station.site], station.name),
                    resource_type: ResourceType::WorkCenter,
                    site_location_id: sched_key(Row::Site, station.site),
                    calendar_id: sched_key(Row::Shift, 0),
                    efficiency_factor: Decimal::ONE,
                })
                .collect(),
            operations: made.collect(),
            ..StaticSchedule::default()
        }
    }

    fn operations(&self, good: usize, steps: &[Step]) -> Vec<SchedOperation> {
        let rows = steps.iter().zip(1..).enumerate();
        rows.map(|(n, (step, line))| SchedOperation {
            op_id: sched_key(Row::Operation, part_of(good, n)),
            durable_key: self.operation_number(good, n),
            line_number: line * 10,
            remaining_qty: Decimal::ONE,
            run_duration: RunDuration::RatePerHour(step.rate),
            base_setup_s: 0,
            setup_family_id: None,
            queue_s: 0,
            move_s: 0,
            wait_s: 0,
            setup_interruptible: false,
            run_interruptible: true,
            prior_planned_start_at: None,
            material_status: MaterialStatus::NotRequired,
            requirements: vec![ResourceRequirement {
                line_number: 1,
                selector: ResourceSelector::Specific(sched_key(Row::Resource, step.station)),
                quantity: 1,
                phase: RequirementPhase::SetupAndRun,
                assignment_policy: AssignmentPolicy::SameResource,
                is_primary: true,
            }],
        })
        .collect()
    }

    fn factory(&self, schedule: StaticSchedule) -> Result<FactoryData, SimError> {
        let days = schedule.local_days.iter().map(|day| ClockDay {
            first_midnight_at: day.start_at,
            local: *day,
        });
        let cutoffs = schedule.receiving_cutoffs.iter();
        let cutoffs = cutoffs.map(|(site, list)| (ExtKey(site.0.clone()), list.clone()));
        let clock = SimClock::new(date(0), days.collect(), cutoffs.collect())?;
        let mut routes = Routes::default();
        for (n, good) in self.goods.iter().enumerate() {
            let Supply::Make { steps, parts } = &good.supply else {
                continue;
            };
            routes.operations.insert(key(Row::Revision, n), steps.len());
            for (row, part) in parts.iter().enumerate() {
                let line = RouteLine {
                    bom_revision_id: key(Row::Revision, n),
                    operation: part.step,
                    durable_key: self.line_number(n, row, part).into(),
                };
                routes.lines.insert(key(Row::Line, part_of(n, row)), line);
            }
        }
        let items = self.item_names().into_iter().enumerate();
        let sites = self.sites.iter().enumerate();
        let whole_items = items.clone().filter(|_| self.whole_units);
        Ok(FactoryData {
            clock,
            schedule,
            routes,
            processing_days: BTreeMap::new(),
            names: Names {
                items: items
                    .map(|(n, name)| (key(Row::Item, n), name.to_owned()))
                    .collect(),
                sites: sites
                    .map(|(n, name)| (key(Row::Site, n), name.clone()))
                    .collect(),
            },
            pools: BTreeMap::from([(key(Row::Pool, 0), "COMMON".to_owned())]),
            whole_items: whole_items.map(|(n, _)| key(Row::Item, n)).collect(),
            made_items: self.made_items(),
        })
    }

    // Each good has one source. A transfer counts as the source at its origin.
    fn made_items(&self) -> BTreeSet<NodeKey> {
        let made = self.goods.iter().filter(|good| {
            let mut origin = *good;
            while let Supply::Transfer { from } = origin.supply {
                origin = &self.goods[self.good_at(&origin.item, from)];
            }
            matches!(origin.supply, Supply::Make { .. })
        });
        made.map(|good| NodeKey {
            item_id: key(Row::Item, self.item(&good.item)),
            site_location_id: key(Row::Site, good.site),
        })
        .collect()
    }
}

// All seconds of the plants fit a day of the fixture clock.
const _: () = assert!(DAY_S == 24 * HOUR_S);

/// Case A: one station, and a pump that needs a motor. Three sales, one each week.
///
/// Each lot is one unit and fills one day.
pub fn case_a() -> PlantSpec {
    let mut plant = PlantSpec::new("A", 26);
    plant.station("machine", "main");
    plant.buy("wire", "main", 3);
    plant.make("motor", "main", 1, &[("machine", 8)], &[("wire", 2, 0)]);
    plant.make("pump", "main", 1, &[("machine", 8)], &[("motor", 1, 0)]);
    plant.sale("pump", 2, 9);
    plant.sale("pump", 1, 16);
    plant.sale("pump", 3, 23);
    plant
}

/// Case B: one station and two products, each with one made part.
///
/// The motor has its first need in January, before the ring. After the first pump starts,
/// the next need of the motor is in February, after the need of the ring. The later lots
/// fill every hour of twelve days, so the order of the items decides who gets which day.
pub fn case_b() -> PlantSpec {
    let mut plant = PlantSpec::new("B", 44);
    plant.station("machine", "main");
    plant.buy("wire", "main", 3);
    plant.buy("steel", "main", 5);
    plant.make("motor", "main", 1, &[("machine", 8)], &[("wire", 2, 0)]);
    plant.make("pump", "main", 1, &[("machine", 8)], &[("motor", 1, 0)]);
    plant.make("ring", "main", 1, &[("machine", 8)], &[("steel", 1, 0)]);
    plant.make("gate", "main", 1, &[("machine", 8)], &[("ring", 1, 0)]);
    plant.sale("pump", 1, 12);
    plant.sale("gate", 2, 35);
    plant.sale("pump", 4, 40);
    plant
}

/// Case C: three levels, three stations and ten sales, about 70 percent load.
///
/// The bought parts have lead times of three to ten days. The plant is closed on
/// weekends. Each lot fills half a shift.
pub fn case_c() -> PlantSpec {
    let mut plant = PlantSpec::new("C", 61);
    plant.workday_mask = 0b001_1111;
    plant.combine_days = 7;
    for station in ["saw", "mill", "bench"] {
        plant.station(station, "main");
    }
    plates_and_frames(&mut plant);
    plant.buy("wire", "main", 5);
    plant.make("shaft", "main", 4, &[("saw", 4)], &[("steel", 1, 0)]);
    plant.make(
        "motor",
        "main",
        4,
        &[("mill", 4)],
        &[("shaft", 1, 0), ("wire", 3, 0)],
    );
    products(&mut plant);
    plant
}

/// Case C with opening stock at the soft floor.
pub fn case_c_with_safety_stock() -> PlantSpec {
    let mut plant = case_c();
    for good in &mut plant.goods {
        good.safety_stock = match good.item.as_str() {
            "bolt" => 8,
            "wire" => 6,
            "steel" | "plate" | "frame" | "shaft" | "motor" => 4,
            _ => 0,
        };
        good.stock = good.safety_stock;
    }
    plant
}

/// Case D: case C with a second site that makes the motor and sends it in two days.
pub fn case_d() -> PlantSpec {
    let mut plant = PlantSpec::new("D", 61);
    plant.workday_mask = 0b001_1111;
    plant.combine_days = 7;
    plant.sites.push("east".to_owned());
    for station in ["saw", "mill", "bench"] {
        plant.station(station, "main");
    }
    plant.station("lathe", "east");
    plant.station("winder", "east");
    plates_and_frames(&mut plant);
    plant.buy("steel", "east", 10);
    plant.buy("wire", "east", 5);
    plant.make("shaft", "east", 4, &[("lathe", 4)], &[("steel", 1, 0)]);
    plant.make(
        "motor",
        "east",
        4,
        &[("winder", 4)],
        &[("shaft", 1, 0), ("wire", 3, 0)],
    );
    plant.transfer("motor", "main", "east", 2);
    products(&mut plant);
    plant
}

fn plates_and_frames(plant: &mut PlantSpec) {
    plant.buy("steel", "main", 10);
    plant.buy("bolt", "main", 3);
    plant.make("plate", "main", 4, &[("saw", 4)], &[("steel", 2, 0)]);
    plant.make("frame", "main", 4, &[("mill", 4)], &[("plate", 1, 0)]);
}

fn products(plant: &mut PlantSpec) {
    plant.make(
        "pump",
        "main",
        4,
        &[("bench", 4)],
        &[("motor", 1, 0), ("bolt", 4, 0)],
    );
    plant.make(
        "fan",
        "main",
        4,
        &[("bench", 4)],
        &[("motor", 1, 0), ("steel", 1, 0)],
    );
    plant.make(
        "gate",
        "main",
        4,
        &[("bench", 4)],
        &[("frame", 1, 0), ("bolt", 2, 0)],
    );
    for (item, quantity, day) in [
        ("pump", 16, 31),
        ("gate", 16, 32),
        ("fan", 12, 35),
        ("pump", 12, 38),
        ("gate", 20, 42),
        ("fan", 16, 45),
        ("pump", 20, 49),
        ("gate", 16, 52),
        ("fan", 16, 56),
        ("pump", 20, 58),
    ] {
        plant.sale(item, quantity, day);
    }
}

/// Check the daily lots of case C against open supply on its MRP dates.
pub fn check_open_orders(s: &PlanningSnapshot, result: &mrp_core::PlanningResult) {
    for lot in &result.planned_orders {
        let Some(due) = lot.mrp_due_date else {
            continue;
        };
        let mut receipts = Decimal::ZERO;
        let mut later = Decimal::ZERO;
        for order in s.supplies.iter().filter(|o| o.node == lot.node) {
            if let Some(day) = order.mrp_dates.map(|d| d.due).or(order.available_date) {
                if day <= due {
                    receipts += order.remaining_qty;
                } else if day <= lot.available_date {
                    later += order.remaining_qty;
                }
            }
        }
        if later.is_zero() {
            continue;
        }
        let stock: Decimal = s
            .opening_stock
            .iter()
            .filter(|o| o.node == lot.node)
            .map(|o| o.free_qty)
            .sum();
        let earlier: Decimal = result
            .planned_orders
            .iter()
            .filter(|o| o.node == lot.node && (o.mrp_due_date, o.id) < (Some(due), lot.id))
            .map(|o| o.quantity)
            .sum();
        let needs: Decimal = result
            .requirements
            .iter()
            .filter(|r| r.node == lot.node && r.need_date <= due)
            .map(|r| r.required_qty)
            .sum();
        let safety: Decimal = s
            .policies
            .iter()
            .filter(|p| p.item_id == lot.node.item_id)
            .map(|p| p.safety_stock_qty)
            .sum();
        let gap = needs + safety - stock - receipts - earlier;
        assert!(
            gap > later,
            "On {} open orders cover {gap} by {} for {lot:?}",
            s.snapshot_date,
            lot.available_date
        );
    }
}

/// Check final units in case C, in item number order.
pub fn check_final_units(units: impl Iterator<Item = Decimal>, extra: i32, scrap: i32) {
    let pumps = 68 + extra;
    let motors = pumps + 44;
    let shafts = motors + 4 * scrap;
    let expected = [
        4 * pumps + 104,
        44,
        52,
        52,
        motors,
        52,
        pumps,
        shafts,
        shafts + 148,
        3 * motors,
    ];
    assert_eq!(units.collect::<Vec<_>>(), expected.map(Decimal::from));
}

/// One four-hour job with no parts.
pub fn short_job() -> PlantSpec {
    let mut plant = PlantSpec::new("short", 8);
    plant.station("machine", "main");
    plant.make("pump", "main", 1, &[("machine", 4)], &[]);
    plant.sale("pump", 1, 4);
    plant
}

/// Check that MRP keeps one open job and all four hours today.
pub fn check_open_job(s: &PlanningSnapshot) -> Result<(), mrp_core::PlanError> {
    let today = s.snapshot_date;
    let result = mrp_core::plan(s)?;
    assert!(result.planned_orders.is_empty());
    let loads: Vec<_> = result
        .capacity_loads
        .iter()
        .map(|l| (l.load_date, l.existing_s))
        .collect();
    assert_eq!(loads, [(today, 14400)]);
    assert_eq!(s.supplies.len(), 1);
    assert_eq!(s.supplies[0].revised_eta_date, Some(today));
    Ok(())
}
