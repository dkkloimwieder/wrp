//! Start data of a run: the factory, the costs and the inputs of each policy.
//!
//! The caller reads everything before the run. The trials share it and never
//! change it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{DemandOccurrence, DemandRef, ExtKey, NodeKey, PlanningSnapshot, SupplyType};
use rust_decimal::Decimal;
use sched_core::StaticSchedule;

use crate::assign::Routes;
use crate::basis::CostBasis;
use crate::calendar::SimClock;
use crate::charts::{ChartInput, ChartPlan, SalesLineOwner};
use crate::engine::{Factory, Names};
use crate::settings::RunSettings;
use crate::world::{OpenPurchase, OpenSale, Opening};
use crate::{SimError, error};

/// Data of the factory that every policy shares.
#[derive(Debug, Clone)]
pub struct FactoryData {
    /// Dates of the run and its extra days, past the horizon of the last plan.
    pub clock: SimClock,
    /// Calendars, stations and routes in seconds of the run.
    pub schedule: StaticSchedule,
    /// Operations and parts of every BOM revision.
    pub routes: Routes,
    /// Working days of goods processing by item and site. Absent means none.
    pub processing_days: BTreeMap<NodeKey, u32>,
    /// Business numbers of items and sites.
    pub names: Names,
    /// Business number of each demand pool.
    pub pools: BTreeMap<ExtKey, String>,
}

impl FactoryData {
    /// Returns the part that the main loop reads.
    pub fn factory(&self) -> Factory<'_> {
        Factory {
            clock: &self.clock,
            schedule: &self.schedule,
            processing_days: &self.processing_days,
            names: &self.names,
        }
    }
}

/// Inputs of MRP for one set of planning settings.
///
/// Policies that differ only in the scheduler or in the days of their plans
/// can share them.
#[derive(Debug, Clone)]
pub struct PlanningInputs {
    /// Master data for every planning day. Stock, orders and demand are empty.
    pub snapshot: PlanningSnapshot,
    /// Sales lines and releases with their quantities on the start date.
    pub sales: Vec<DemandOccurrence>,
    /// All forecast buckets of the scenario.
    pub forecasts: Vec<DemandOccurrence>,
    /// Sales lines without a date. Their shipped units consume no forecast.
    pub undated: BTreeSet<DemandRef>,
    /// Whether the planner calculates the horizon of a planning day that has none yet.
    ///
    /// So a run that needs no extra days does not wait for their horizons. The snapshot
    /// must cover all of them.
    pub later_horizons: bool,
    /// Calendar of each vendor that has one.
    pub vendor_calendars: BTreeMap<ExtKey, ExtKey>,
    /// Stock, purchases, sales and stations of the factory on the start date.
    pub opening: Opening,
}

/// Rows that a planning snapshot does not contain.
#[derive(Debug, Clone, Default)]
pub struct SalesDetails {
    /// Sales line of each release.
    pub release_lines: BTreeMap<ExtKey, ExtKey>,
    /// Sales lines without a date.
    pub undated: BTreeSet<DemandRef>,
}

impl PlanningInputs {
    /// Splits a snapshot of the start date into master data and the state of the factory.
    ///
    /// The snapshot covers all planning days. Its demand is the pool for all
    /// of them.
    ///
    /// # Errors
    ///
    /// Returns invalid start data for everything that the simulation does not
    /// support: open jobs and transfers, reservations, stock with an expiration
    /// date and purchases without a date from the start date on.
    pub fn new(
        mut snapshot: PlanningSnapshot,
        details: &SalesDetails,
        stations: Vec<sched_core::ExtKey>,
    ) -> Result<Self, SimError> {
        let reserved = !snapshot.hard_allocations.is_empty()
            || !snapshot.blocked_inventory.is_empty()
            || snapshot
                .opening_stock
                .iter()
                .any(|row| !row.hard_inventory.is_empty());
        if reserved {
            return Err(error::invalid_start("reservations are not supported"));
        }
        let mut opening = Opening {
            stations,
            ..Opening::default()
        };
        for row in std::mem::take(&mut snapshot.opening_stock) {
            if !row.expiring.is_empty() {
                return Err(error::invalid_start(format!(
                    "stock of item {} has an expiration date",
                    row.node.item_id.0
                )));
            }
            opening.stock.push((row.node, row.free_qty));
        }

        let vendors = snapshot
            .sources
            .iter()
            .map(|s| (&s.vendor_id, &s.vendor_calendar_id));
        let orders = snapshot
            .supplies
            .iter()
            .map(|s| (&s.vendor_id, &s.vendor_calendar_id));
        let vendor_calendars = vendors
            .chain(orders)
            .filter_map(|(vendor, calendar)| Some((vendor.clone()?, calendar.clone()?)))
            .collect();
        for row in std::mem::take(&mut snapshot.supplies) {
            let known = matches!(
                row.supply_type,
                SupplyType::PurchaseOrderLine | SupplyType::PurchaseOrderLineRelease
            );
            let date = row.fixed_receipt_date;
            let Some(promised_date) = date.filter(|d| known && *d >= snapshot.snapshot_date) else {
                return Err(error::invalid_start(format!(
                    "{} is not a purchase with a date from the start date on",
                    row.durable_key
                )));
            };
            opening.purchases.push(OpenPurchase {
                durable_key: row.durable_key,
                node: row.node,
                quantity: row.remaining_qty,
                received_qty: row.received_qty,
                issue_date: row.start_date,
                promised_date,
                vendor_id: row.vendor_id,
            });
        }

        let (forecasts, sales): (Vec<_>, Vec<_>) = std::mem::take(&mut snapshot.demands)
            .into_iter()
            .partition(|row| matches!(row.demand, DemandRef::Forecast(_)));
        for row in &sales {
            let line = match &row.demand {
                DemandRef::SalesOrderLine(id) => id,
                DemandRef::SalesOrderLineRelease(id) => {
                    details.release_lines.get(id).ok_or_else(|| {
                        error::invalid_start(format!("{} has no sales line", row.durable_key))
                    })?
                }
                other => {
                    return Err(error::invalid_start(format!("{other:?} is not a sale")));
                }
            };
            // A shipped line only consumes its forecast.
            if row.quantity > Decimal::ZERO {
                opening.sales.push(OpenSale {
                    durable_key: row.durable_key.clone(),
                    demand: row.demand.clone(),
                    line: line.clone(),
                    node: row.node.clone(),
                    need_date: row.need_date,
                    quantity: row.quantity,
                    fulfilled_qty: row.fulfilled_qty,
                    priority: row.priority,
                });
            }
        }
        Ok(Self {
            snapshot,
            sales,
            forecasts,
            undated: details.undated.clone(),
            later_horizons: false,
            vendor_calendars,
            opening,
        })
    }
}

/// One policy in one condition. It has all trials of this pair.
///
/// The order of the cases has the policy first. So all conditions of the first
/// policy come before the second policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Case {
    /// Position of the policy in the settings, from zero.
    pub policy: usize,
    /// Position of the condition in the settings, from zero.
    pub condition: usize,
}

impl Case {
    /// Returns the policy number and the condition number of the results, from one.
    #[must_use]
    pub fn numbers(self) -> (u32, u32) {
        // Valid settings have at most 50 cases.
        let number = |position| u32::try_from(position).unwrap_or(u32::MAX - 1) + 1;
        (number(self.policy), number(self.condition))
    }
}

/// Start data of one case.
#[derive(Debug, Clone)]
pub struct CaseStart {
    /// The policy and the condition.
    pub case: Case,
    /// Position of the planning inputs in [StartData::bases].
    pub base: usize,
    /// Calculation horizon of each planning day.
    pub horizons: Arc<BTreeMap<NaiveDate, NaiveDate>>,
}

/// Start data of one condition.
#[derive(Debug, Clone)]
pub struct ConditionStart {
    /// The factory that all policies share in this condition.
    pub factory: Arc<FactoryData>,
}

/// Everything that a run needs after the last read of the database.
#[derive(Debug)]
pub struct StartData {
    /// Settings with a value in every field.
    pub settings: RunSettings,
    /// Standard costs, rates and counted days.
    pub basis: CostBasis,
    /// Planning inputs with the stored data, one for each set of planning settings.
    pub bases: Vec<Arc<PlanningInputs>>,
    /// Data of each condition in the order of the settings.
    pub conditions: Vec<ConditionStart>,
    /// Data of each case, in the order of [Case].
    pub cases: Vec<CaseStart>,
    /// Order and customer of each open sales line.
    pub owners: BTreeMap<ExtKey, SalesLineOwner>,
    /// Facts about the data that do not prevent the run.
    pub warnings: Vec<String>,
}

impl StartData {
    /// Decides what every trial records for the charts.
    ///
    /// An item of the settings without a source records nothing and gives a warning.
    ///
    /// # Errors
    ///
    /// Returns the errors of [ChartPlan::new].
    pub fn chart_plan(&self) -> Result<ChartPlan, SimError> {
        // The names, the dates and the costs are the same in every condition.
        let missing = || error::invalid_start("each run needs a condition and a policy");
        let factory = &self.conditions.first().ok_or_else(missing)?.factory;
        // A policy changes no sale, so each condition has one list.
        let base = self.bases.first().ok_or_else(missing)?;
        let names = factory.names.items.iter();
        let ids: BTreeMap<_, _> = names.map(|(id, number)| (number, id)).collect();
        let listed = self.settings.stock_items.iter();
        let mut plan = ChartPlan::new(&ChartInput {
            clock: &factory.clock,
            basis: &self.basis,
            trials: self.settings.trials,
            cases: self
                .cases
                .iter()
                .map(|start| (start.case, base.opening.sales.as_slice()))
                .collect(),
            owners: &self.owners,
            stock_items: listed
                .clone()
                .filter_map(|number| ids.get(number).copied().cloned())
                .collect(),
        })?;
        let absent = listed.filter(|number| {
            let id = ids.get(number);
            id.is_none_or(|id| self.basis.places_of(id).len() == 0)
        });
        let absent: Vec<_> = absent.map(String::as_str).collect();
        if !absent.is_empty() {
            plan.warn(format!(
                "The stock history leaves out chosen items without a source: {}.",
                absent.join(", ")
            ));
        }
        Ok(plan)
    }

    /// Returns the planning inputs of a case.
    ///
    /// Cases without a change of the stored data share them.
    ///
    /// # Errors
    ///
    /// Returns invalid start data if the case names inputs that do not exist.
    pub fn inputs(&self, case: &CaseStart) -> Result<Arc<PlanningInputs>, SimError> {
        let base = self.bases.get(case.base);
        base.cloned()
            .ok_or_else(|| error::invalid_start("each case needs its planning inputs"))
    }
}
