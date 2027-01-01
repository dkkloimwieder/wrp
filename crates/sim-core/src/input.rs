//! Start data of a run: the factory, the costs and the inputs of each policy.
//!
//! The caller reads everything before the run. The trials share it and never
//! change it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{
    DemandOccurrence, DemandRef, ExtKey, NodeKey, OrderType, PlanningSnapshot, SourceType,
    SupplyOccurrence, SupplyType, sources_for,
};
use rust_decimal::Decimal;
use sched_core::StaticSchedule;

use crate::assign::Routes;
use crate::basis::CostBasis;
use crate::calendar::SimClock;
use crate::charts::{ChartInput, ChartPlan, SalesLineOwner};
use crate::demand::AverageDemand;
use crate::engine::{Factory, Names};
use crate::extra_hours::LongerHours;
use crate::item_settings::{ItemChange, ItemContext};
use crate::settings::{Condition, Policy, RunSettings, VendorChoice};
use crate::vendors::{self, VendorData};
use crate::world::{OpenPurchase, OpenSale, Opening};
use crate::{SimError, conditions, error, item_settings};

/// Data of the factory that every policy shares.
#[derive(Debug, Clone)]
pub struct FactoryData {
    /// Component yields before policy changes.
    pub component_yields: BTreeMap<ExtKey, Decimal>,
    /// Operation yields by source before policy changes.
    pub operation_yields: BTreeMap<ExtKey, Vec<Decimal>>,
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
    /// Items whose quantities are whole numbers of base units.
    pub whole_items: BTreeSet<ExtKey>,
    /// Items that a site makes or gets from a site that makes them. All others are bought.
    /// [item_settings::made_items] gives them.
    pub made_items: BTreeSet<NodeKey>,
}

impl FactoryData {
    /// Returns the part that the main loop reads.
    pub fn factory(&self) -> Factory<'_> {
        Factory {
            clock: &self.clock,
            schedule: &self.schedule,
            processing_days: &self.processing_days,
            names: &self.names,
            whole_items: &self.whole_items,
            made_items: &self.made_items,
        }
    }
}

/// Inputs of MRP for one set of planning settings.
///
/// Policies that differ only in the scheduler or in the days of their plans
/// can share them.
#[derive(Debug, Clone)]
pub struct PlanningInputs {
    /// Master data for every planning day. Firm parts stay until open orders are loaded.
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
    /// Stock, orders, sales and stations of the factory on the start date.
    pub opening: Opening,
    /// Open transfers and work orders. [Self::load_open_orders] puts them into the opening.
    pub open_orders: Vec<SupplyOccurrence>,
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
    /// A purchase past its receipt date is expected on the start date, as in MRP. It keeps
    /// its old date as the wanted one, so it still covers the need of that date.
    ///
    /// # Errors
    ///
    /// Returns invalid start data for everything that the simulation does not
    /// support: reservations, stock with an expiration date and purchases without a
    /// receipt date.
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
        let mut open_orders = Vec::new();
        let by_id: BTreeMap<_, _> = snapshot.sources.iter().map(|s| (&s.id, s)).collect();
        let mut offers = BTreeMap::<_, Vec<_>>::new();
        let bought = snapshot.sources.iter();
        for row in bought.filter(|row| row.source_type == SourceType::Buy) {
            let key = (&row.item_id, &row.site_location_id, &row.vendor_id);
            offers.entry(key).or_default().push(row);
        }
        // The same rule as for the source of an open work order.
        let own_sources = offers.into_iter().filter_map(|(key, rows)| {
            let (_, valid) = sources_for(&rows, snapshot.snapshot_date, &snapshot);
            let first = valid.into_iter().min_by_key(|row| (row.priority, &row.id));
            Some((key, first?.clone()))
        });
        let own_sources: BTreeMap<_, _> = own_sources
            .map(|((item, site, vendor), row)| ((item.clone(), site.clone(), vendor.clone()), row))
            .collect();
        for row in std::mem::take(&mut snapshot.supplies) {
            let bought = matches!(
                row.supply_type,
                SupplyType::PurchaseOrderLine | SupplyType::PurchaseOrderLineRelease
            );
            // A firm planned order counts as released.
            if !bought && row.firm_planned_order_type != Some(OrderType::Purchase) {
                // An order without open units only waits for its parts.
                if row.remaining_qty > Decimal::ZERO {
                    open_orders.push(row);
                }
                continue;
            }
            let Some(date) = row.fixed_receipt_date else {
                return Err(error::invalid_start(format!(
                    "{} is a purchase without a receipt date",
                    row.durable_key
                )));
            };
            let start = snapshot.snapshot_date;
            // A firm order names its source, and only this source knows the vendor.
            let source = match &row.item_source_id {
                Some(id) => by_id.get(id).copied(),
                None => own_sources.get(&(
                    row.node.item_id.clone(),
                    row.node.site_location_id.clone(),
                    row.vendor_id.clone(),
                )),
            };
            let item_source_id = source.map(|source| source.id.clone());
            let vendor_id = row
                .vendor_id
                .or_else(|| source.and_then(|source| source.vendor_id.clone()));
            opening.purchases.push(OpenPurchase {
                durable_key: row.durable_key,
                node: row.node,
                quantity: row.remaining_qty,
                received_qty: row.received_qty,
                issue_date: row.start_date,
                promised_date: date.max(start),
                wanted_date: row.wanted_date.or((date < start).then_some(date)),
                receipt_date: date,
                item_source_id,
                vendor_id,
            });
        }

        let mut forecasts = Vec::new();
        let mut sales = Vec::new();
        for row in std::mem::take(&mut snapshot.demands) {
            if row.enables_supply.is_none() {
                if matches!(row.demand, DemandRef::Forecast(_)) {
                    forecasts.push(row);
                } else {
                    sales.push(row);
                }
            } else if matches!(row.demand, DemandRef::FirmPlannedOrderLine(_))
                && row.bom_operation_line_id.is_some()
            {
                // Keep the saved quantities until the factory has its jobs.
                snapshot.demands.push(row);
            }
        }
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
            open_orders,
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
        // Valid settings have at most 1,000 cases.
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
    /// What the item settings of the policy changed.
    pub item_changes: Vec<ItemChange>,
    /// Why MRP refuses the changed data of this case. The stored data is valid.
    pub fault: Option<String>,
    /// The factory and the hours of a policy with extra hours. Absent means those of all cases.
    /// [StartData::add_extra_hours] sets it.
    pub longer: Option<LongerHours>,
}

/// Start data of one condition.
#[derive(Debug, Clone)]
pub struct ConditionStart {
    /// The factory that all policies share in this condition.
    pub factory: Arc<FactoryData>,
    /// Average demand of the items.
    pub demand: AverageDemand,
}

/// Everything that a run needs after the last read of the database.
#[derive(Debug)]
pub struct StartData {
    /// Settings with a value in every field.
    pub settings: RunSettings,
    /// Standard costs, rates and counted days.
    pub basis: CostBasis,
    /// Facts about the stored items.
    pub context: ItemContext,
    /// Prices and reliability of the vendors.
    pub vendors: Arc<VendorData>,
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
    /// Checks the charts for a run that writes each finished case.
    ///
    /// Returns the warnings and the sales lines without a cost.
    ///
    /// # Errors
    ///
    /// Returns the errors of [ChartPlan::new].
    pub fn check_case_charts(&self) -> Result<(Vec<String>, Vec<ExtKey>), SimError> {
        let plan = self.case_chart_plan(crate::runner::threads(&self.settings))?;
        Ok((
            plan.warnings().to_vec(),
            plan.lines_without_cost().into_iter().cloned().collect(),
        ))
    }

    /// Decides what every trial records when the caller keeps all cases.
    ///
    /// # Errors
    ///
    /// Returns the errors of [ChartPlan::new].
    pub fn chart_plan(&self) -> Result<ChartPlan, SimError> {
        // The dates and the costs are the same in every condition.
        let missing = || error::invalid_start("each run needs a condition and a policy");
        let factory = &self.conditions.first().ok_or_else(missing)?.factory;
        // A policy changes no sale, so each condition has one list.
        let base = self.bases.first().ok_or_else(missing)?;
        let mut sales = Vec::with_capacity(self.settings.conditions.len());
        let whole = base.snapshot.whole_items();
        for condition in &self.settings.conditions {
            sales.push(conditions::chart_sales(
                &base.opening.sales,
                condition,
                &whole,
                self.settings.seed,
            )?);
        }
        let mut cases = Vec::with_capacity(self.cases.len());
        for start in &self.cases {
            let inputs = sales.get(start.case.condition).ok_or_else(missing)?;
            cases.push((start.case, inputs.as_ref()));
        }
        ChartPlan::new(&ChartInput {
            clock: &factory.clock,
            basis: &self.basis,
            trials: self.settings.trials,
            cases,
            owners: &self.owners,
        })
    }

    /// Returns the planning inputs of a case with the changes of its condition and policy.
    ///
    /// Cases without a change of the stored data share them. A copy with changes
    /// can be large, so nobody keeps it after the trial.
    ///
    /// # Errors
    ///
    /// Returns invalid start data if the case names data that does not exist, and
    /// the errors of [changed_inputs].
    pub fn inputs(&self, start: &CaseStart) -> Result<Arc<PlanningInputs>, SimError> {
        let missing = || error::invalid_start("each case needs its planning inputs");
        let base = self.bases.get(start.base).ok_or_else(missing)?;
        let Case { policy, condition } = start.case;
        let data = self.conditions.get(condition).ok_or_else(missing)?;
        let policy = self.settings.policies.get(policy).ok_or_else(missing)?;
        let condition = self.settings.conditions.get(condition);
        let condition = condition.ok_or_else(missing)?;
        let mut inputs = if changes_inputs(policy, condition) {
            let seed = self.settings.seed;
            let items = (&self.context, &data.demand);
            let vendors = &self.vendors;
            let (inputs, _) = changed_inputs(base, policy, condition, seed, items, vendors)?;
            Arc::new(inputs)
        } else {
            Arc::clone(base)
        };
        if let Some(longer) = &start.longer {
            longer.add_to(&mut inputs);
        }
        Ok(inputs)
    }

    /// Returns the factory of a case. Read it here and not in the condition, because a policy
    /// can have extra hours.
    ///
    /// # Panics
    ///
    /// Panics if the condition of the case does not exist.
    #[must_use]
    pub fn factory_of<'a>(&'a self, start: &'a CaseStart) -> &'a FactoryData {
        let stored = || &self.conditions[start.case.condition].factory;
        let longer = start.longer.as_ref().map(|longer| &longer.factory);
        longer.unwrap_or_else(stored)
    }

    /// Returns the costs and the open hours of a case.
    #[must_use]
    pub fn basis_of<'a>(&'a self, start: &'a CaseStart) -> &'a CostBasis {
        let longer = start.longer.as_ref();
        longer.map_or(&self.basis, |longer| &longer.basis)
    }
}

/// Returns whether a case has other planning inputs than the stored data.
#[must_use]
pub fn changes_inputs(policy: &Policy, condition: &Condition) -> bool {
    condition.changes_data()
        || !policy.item_settings.is_empty()
        || policy.vendor_choice != VendorChoice::Stored
}

/// Copies the stored inputs and applies first the condition and then the policy.
///
/// The second value has what the item settings changed.
///
/// # Errors
///
/// Returns an error if a changed value is outside the numbers of MRP.
pub fn changed_inputs(
    base: &PlanningInputs,
    policy: &Policy,
    condition: &Condition,
    seed: u64,
    (context, demand): (&ItemContext, &AverageDemand),
    vendors: &VendorData,
) -> Result<(PlanningInputs, Vec<ItemChange>), SimError> {
    let mut inputs = base.clone();
    conditions::apply(&mut inputs, condition, seed)?;
    // The lead times of the condition count, and the first source decides the horizon.
    vendors::choose(&mut inputs, policy.vendor_choice, vendors);
    let changes = item_settings::apply(&mut inputs, policy, context, demand)?;
    Ok((inputs, changes))
}
