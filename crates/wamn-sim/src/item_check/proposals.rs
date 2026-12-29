//! The proposed change of each problem, in the form that the start of a test accepts.
//!
//! The run has no copy of the planning policies. So the present settings are those of the
//! catalog with the changes of the policy of the run, as in the policy without a change of a
//! test.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::problems::{ItemValues, Problem};
use sim_core::proposals::{ItemFacts, NoProposal, Proposal, SupplyType, propose};
use sim_core::settings::{Change, CombineDays, ItemChanges, ItemEntry, ItemGroup, Policy};
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use super::ItemRow;
use crate::RunRecord;
use crate::store::decode;

fn days_of(stored: Option<i32>) -> Option<u32> {
    stored.and_then(|days| u32::try_from(days).ok())
}

type Place = (Uuid, Uuid);

#[derive(Debug, FromRow)]
struct Present {
    item_id: Uuid,
    site_location_id: Uuid,
    whole_units: bool,
    planning_method: String,
    pool_isolated: bool,
    lot_sizing_rule: String,
    safety_stock_qty: Decimal,
    period_order_days: Option<i32>,
    combine_days: i32,
    source_type: Option<String>,
    max_order_qty: Option<Decimal>,
    only_made: bool,
}

/// The present settings of some items with the policy of the run.
pub(super) struct Settings {
    policy: Policy,
    rows: BTreeMap<Place, Present>,
}

/// The change of a policy for one item. The error means that its group is not known.
fn change<T: Copy + PartialEq>(
    entry: Option<Change<T>>,
    groups: &ItemChanges<T>,
    supply: SupplyType,
) -> Result<Option<Change<T>>, NoProposal> {
    let Some(groups) = groups.as_ref().filter(|_| entry.is_none()) else {
        return Ok(entry);
    };
    let possible: &[ItemGroup] = match supply {
        SupplyType::Bought => &[ItemGroup::Purchased],
        SupplyType::Made => &[ItemGroup::Assembly, ItemGroup::Finished],
        // The group is the one of the origin.
        SupplyType::Transferred => &ItemGroup::ALL,
    };
    let first = groups.get(possible[0]).copied();
    if possible
        .iter()
        .all(|group| groups.get(*group).copied() == first)
    {
        Ok(first)
    } else {
        Err(NoProposal::PresentUnknown)
    }
}

impl Settings {
    /// Reads the settings of the items from the catalog.
    pub(super) async fn read(
        db: &mut PgConnection,
        record: &RunRecord,
        policy: u32,
        places: &[Place],
    ) -> sqlx::Result<Self> {
        let index = usize::try_from(policy).ok().and_then(|n| n.checked_sub(1));
        let settings = record.settings["policies"].get(index.unwrap_or(usize::MAX));
        let policy = serde_json::from_value(settings.cloned().unwrap_or_default());
        let start: NaiveDate =
            serde_json::from_value(record.settings["start_date"].clone()).map_err(decode)?;
        let rows: Vec<Present> = sqlx::query_as(include_str!("facts.sql"))
            .bind(places.iter().map(|place| place.0).collect::<Vec<_>>())
            .bind(places.iter().map(|place| place.1).collect::<Vec<_>>())
            .bind(start)
            .bind(record.settings["timezone"].as_str().unwrap_or("UTC"))
            .fetch_all(db)
            .await?;
        let rows = rows.into_iter();
        let mut policy: Policy = policy.map_err(decode)?;
        // This private copy is only used for lookups.
        policy
            .item_settings
            .items
            .sort_by(|a, b| (&a.item, &a.site).cmp(&(&b.item, &b.site)));
        Ok(Self {
            policy,
            rows: rows
                .map(|row| ((row.item_id, row.site_location_id), row))
                .collect(),
        })
    }

    /// Returns the proposal of each problem of an item.
    pub(super) fn proposals(
        &self,
        item: &ItemRow,
        values: &ItemValues,
        problems: &[Problem],
    ) -> Vec<Value> {
        let rows = problems.iter().filter_map(|problem| {
            if *problem == Problem::TooMuchStock && problems.contains(&Problem::TooLittleStock) {
                return Some(shown(*problem, Err(NoProposal::TooLittleStock)));
            }
            let facts = self.facts(item, values, *problem);
            let proposal = match facts {
                Ok(facts) => propose(*problem, &facts, values.holding_cost_pct)?,
                Err(_) if *problem == Problem::NotEnoughData => return None,
                Err(reason) => Err(reason),
            };
            Some(shown(*problem, proposal))
        });
        rows.collect()
    }

    /// Collects the values that the rule of a problem reads.
    fn facts(
        &self,
        item: &ItemRow,
        values: &ItemValues,
        problem: Problem,
    ) -> Result<ItemFacts, NoProposal> {
        let row = self.rows.get(&(item.item_id, item.site_location_id));
        let row = row.ok_or(NoProposal::Unknown)?;
        let settings = &self.policy.item_settings;
        let key = (&item.item, &item.site);
        let index = settings
            .items
            .partition_point(|entry| (&entry.item, &entry.site) < key);
        let entry = settings
            .items
            .get(index)
            .filter(|entry| (&entry.item, &entry.site) == key)
            .cloned()
            .unwrap_or_default();
        let supply = match row.source_type.as_deref() {
            Some("make") => SupplyType::Made,
            Some("transfer") => SupplyType::Transferred,
            _ => SupplyType::Bought,
        };
        // Only a purchased item of the common pool with a demand can get a reorder point. An
        // item that another pool also needs has none, but the run does not store that.
        let no_demand = item.daily_demand.is_some_and(|units| units.is_zero());
        let gets_point = supply == SupplyType::Bought
            && !row.pool_isolated
            && !no_demand
            && change(entry.planning_method, &settings.planning_method, supply)?.is_some();
        let orders = Decimal::from(values.orders);
        let days = Decimal::from(values.days) * Decimal::from(values.trials);
        let average = |sum: Decimal| sum.checked_div(orders).unwrap_or_default();
        let mut facts = ItemFacts {
            item: item.item.clone(),
            site: item.site.clone(),
            supply,
            whole_units: row.whole_units,
            reorder_point: row.planning_method == "rop" || gets_point,
            daily_demand: item.daily_demand,
            late_days_p90: days_of(item.late_days_p90),
            delivery_days_late_p90: days_of(item.delivery_days_late_p90),
            untouched_units: values.untouched_qty,
            average_order_qty: average(values.order_qty),
            days_of_order: average(days),
            setup_cost: average(values.setup_cost),
            unit_cost: values.standard_cost,
            max_order_qty: row.max_order_qty,
            ..ItemFacts::default()
        };
        match problem {
            Problem::TooLittleStock | Problem::TooMuchStock => {
                facts.safety_stock_qty = self.safety_stock(row, &entry, supply)?;
            }
            Problem::LotSize | Problem::UnstablePlan => {
                facts.order_period_days = self.order_period(row, &entry, supply)?;
            }
            Problem::SupplyRisk => {
                let early = change(entry.order_early_days, &settings.order_early_days, supply)?;
                facts.order_early_days = early.map_or(0, |change| change.days(0));
            }
            Problem::NotEnoughData => {}
        }
        Ok(facts)
    }

    fn safety_stock(
        &self,
        row: &Present,
        entry: &ItemEntry,
        supply: SupplyType,
    ) -> Result<Decimal, NoProposal> {
        let settings = &self.policy.item_settings;
        let has_quantity = entry.safety_stock_qty.is_some();
        // The planner rounds the units of these days by rules of its own.
        if entry.safety_stock_days.is_some()
            || !has_quantity && change(None, &settings.safety_stock_days, supply)?.is_some()
        {
            return Err(NoProposal::PresentUnknown);
        }
        match change(entry.safety_stock_qty, &settings.safety_stock_qty, supply)? {
            None => Ok(row.safety_stock_qty),
            Some(Change::Set(units)) => Ok(units),
            Some(Change::Percent(_)) => Err(NoProposal::PresentUnknown),
        }
    }

    /// Returns nothing for an item with a fixed order quantity.
    fn order_period(
        &self,
        row: &Present,
        entry: &ItemEntry,
        supply: SupplyType,
    ) -> Result<Option<u32>, NoProposal> {
        let stored = match row.lot_sizing_rule.as_str() {
            "poq" => row.period_order_days,
            "l4l" => Some(row.combine_days),
            _ => return Ok(None),
        };
        let stored = stored
            .and_then(|days| u32::try_from(days).ok())
            .unwrap_or(0);
        // The combined days of the policy win over the group, but not over an entry.
        let combined = match self.policy.combine_days {
            Some(CombineDays::Days(days)) if row.only_made => Some(days),
            _ => None,
        };
        let groups = if combined.is_some() {
            &None
        } else {
            &self.policy.item_settings.order_period_days
        };
        let stored = combined.unwrap_or(stored);
        let change = change(entry.order_period_days, groups, supply)?;
        Ok(Some(change.map_or(stored, |change| change.days(stored))))
    }
}

/// Shows a proposal. `change` is a complete entry of a test.
fn shown(problem: Problem, proposal: Proposal) -> Value {
    let (entry, reason) = match proposal {
        Ok(entry) => (json!(entry), Value::Null),
        Err(reason) => (Value::Null, json!(reason.text())),
    };
    // The entry of a proposal has one setting with one mode.
    let fields = entry.as_object().into_iter().flatten();
    let mut settings = fields.filter(|(key, _)| !matches!(key.as_str(), "item" | "site"));
    let setting = settings.next();
    let mode = setting.and_then(|(_, change)| change.as_object()?.iter().next());
    json!({
        "problem": problem,
        "setting": setting.map(|(key, _)| key),
        "mode": mode.map(|(mode, _)| mode),
        "value": mode.map(|(_, value)| value),
        "change": entry,
        "reason": reason,
    })
}
