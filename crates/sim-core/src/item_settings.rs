//! Changes of the item settings of a policy in the planning inputs.
//!
//! Only the planner sees these changes. The standard costs and all stock values
//! use the stored data.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cost_core::StandardCosts;
use mrp_core::lot_sizing::{self, StartQty};
use mrp_core::pooling::OnlyMade;
use mrp_core::schedule::CalendarIndex;
use mrp_core::{
    DemandOccurrence, ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, NodeKey,
    PlanningMethod, PlanningSnapshot, SourceType, graph,
};
use rust_decimal::Decimal;
use serde::Serialize;

use crate::basis::groups;
use crate::demand::{AverageDemand, in_range, round_quantity, round_up};
use crate::input::{CaseStart, ConditionStart, PlanningInputs};
use crate::registry::{self, Place};
use crate::settings::{
    ByGroup, Change, CombineDays, ItemChanges, ItemEntry, ItemGroup, ItemSettings, PlanningChoice,
    Policy, RunSettings,
};
use crate::vendors::first_sources;
use crate::warm_up::own_days;
use crate::{SimError, error};

/// Days of an order for an item without a period.
const DEFAULT_PERIOD: u32 = 7;
/// Names in one message.
const SHOWN: usize = 10;

/// How the preferred source of an item gets its units.
#[derive(Debug, Clone)]
pub(crate) enum Supply {
    /// A vendor sends them.
    Buy,
    /// Another site sends them.
    Transfer {
        /// The item at the other site.
        origin: NodeKey,
    },
    /// The site makes them.
    Make {
        /// Good units of 100 started units.
        yield_pct: Decimal,
        /// Units of each part for one started unit, with the allowance.
        parts: Vec<(NodeKey, Decimal)>,
    },
}

/// Facts about the stored items that every case shares.
#[derive(Debug, Clone, Default)]
pub struct ItemContext {
    groups: BTreeMap<NodeKey, ItemGroup>,
    /// The source that sets the standard cost.
    preferred: BTreeMap<NodeKey, ExtKey>,
    /// Items whose preferred source is a purchase.
    bought: BTreeSet<NodeKey>,
    /// Every item comes before its parts.
    supplies: Vec<(NodeKey, Supply)>,
    /// Items that a BOM uses in parts of a unit.
    fractional: BTreeSet<ExtKey>,
}

/// Puts every item before its parts. An order that is right already stays the same.
///
/// The sourcing graph has no edge below an item that MRP does not plan, but the need of such
/// an item goes on to its parts.
fn parents_first(supplies: Vec<(NodeKey, Supply)>) -> Vec<(NodeKey, Supply)> {
    let positions = supplies.iter().enumerate();
    let positions: BTreeMap<_, _> = positions.map(|(at, row)| (&row.0, at)).collect();
    let uses = supplies.iter().map(|(_, supply)| {
        let nodes: Vec<&NodeKey> = match supply {
            Supply::Buy => Vec::new(),
            Supply::Transfer { origin } => vec![origin],
            Supply::Make { parts, .. } => parts.iter().map(|(part, _)| part).collect(),
        };
        let found = nodes.into_iter().filter_map(|node| positions.get(node));
        found.copied().collect::<BTreeSet<usize>>()
    });
    let uses: Vec<_> = uses.collect();
    let mut parents = vec![0_usize; uses.len()];
    for part in uses.iter().flatten() {
        parents[*part] += 1;
    }
    let ready = parents.iter().enumerate().filter(|(_, count)| **count == 0);
    let mut ready: BTreeSet<_> = ready.map(|(at, _)| at).collect();
    let mut rows: Vec<_> = supplies.into_iter().map(Some).collect();
    let mut sorted = Vec::with_capacity(rows.len());
    // The first ready position keeps the order of the graph wherever it is right.
    while let Some(at) = ready.pop_first() {
        sorted.extend(rows[at].take());
        for part in &uses[at] {
            parents[*part] -= 1;
            if parents[*part] == 0 {
                ready.insert(*part);
            }
        }
    }
    assert_eq!(
        sorted.len(),
        rows.len(),
        "the calculation of the costs must refuse a cycle of sources"
    );
    sorted
}

fn place(item: &ExtKey, site: &ExtKey) -> NodeKey {
    NodeKey {
        item_id: item.clone(),
        site_location_id: site.clone(),
    }
}

/// Whether the site makes the items of a group, also through a transfer.
fn is_made(group: Option<ItemGroup>) -> bool {
    match group {
        Some(ItemGroup::Finished | ItemGroup::Assembly) => true,
        Some(ItemGroup::Purchased) | None => false,
    }
}

/// Returns the items at a site whose preferred source is a make source.
///
/// A transfer counts as the source at its origin. Every other item is bought, also an item
/// without a standard cost. The use of parts and the scrap allowance of a policy follow this
/// rule, because the loss of a made part is its own scrap.
///
/// # Errors
///
/// Returns invalid start data if the costs name a source that the snapshot does not have.
pub fn made_items(
    snapshot: &PlanningSnapshot,
    costs: &StandardCosts,
) -> Result<BTreeSet<NodeKey>, SimError> {
    let groups = groups(snapshot, costs)?.into_iter();
    let made = groups.filter(|(_, group)| is_made(Some(*group)));
    Ok(made.map(|(node, _)| node).collect())
}

impl ItemContext {
    /// Collects the facts from the stored data.
    ///
    /// Give the snapshot and the answer of [cost_core::standard_costs]. An item without a
    /// standard cost has no source, so no item setting changes it.
    ///
    /// # Errors
    ///
    /// Returns invalid start data if the costs name a source that the snapshot does not
    /// have, and the errors of the sourcing graph.
    pub fn new(snapshot: &PlanningSnapshot, costs: &StandardCosts) -> Result<Self, SimError> {
        let sources: BTreeMap<_, _> = snapshot.sources.iter().map(|s| (&s.id, s)).collect();
        let mut supplies = Vec::with_capacity(costs.preferred.len());
        for node in graph::build(snapshot)?.order {
            let source = costs.preferred.get(&node);
            let Some(source) = source.and_then(|id| sources.get(id)) else {
                continue;
            };
            let supply = match (source.source_type, &source.src_site_location_id) {
                (SourceType::Transfer, Some(site)) => Supply::Transfer {
                    origin: place(&node.item_id, site),
                },
                (SourceType::Make, _) => {
                    let cost = costs.by_source.get(&source.id).into_iter();
                    let parts = cost.flat_map(|cost| &cost.parts).map(|part| {
                        let node = place(&part.component_item_id, &node.site_location_id);
                        (node, part.quantity)
                    });
                    Supply::Make {
                        yield_pct: source.item_yield(),
                        parts: parts.collect(),
                    }
                }
                // MRP refuses a transfer without an origin.
                (SourceType::Buy | SourceType::Transfer, _) => Supply::Buy,
            };
            supplies.push((node, supply));
        }
        let supplies = parents_first(supplies);
        let bought = supplies.iter().filter(|row| matches!(row.1, Supply::Buy));
        let bought = bought.map(|(node, _)| node.clone()).collect();
        let parts = costs.by_source.values().flat_map(|cost| &cost.parts);
        let parts = parts.filter(|part| !part.net_quantity.fract().is_zero());
        Ok(Self {
            groups: groups(snapshot, costs)?,
            preferred: costs.preferred.clone(),
            bought,
            supplies,
            fractional: parts.map(|part| part.component_item_id.clone()).collect(),
        })
    }

    pub(crate) fn supplies(&self) -> &[(NodeKey, Supply)] {
        &self.supplies
    }

    /// Returns the items that a BOM uses in parts of a unit, without the allowance.
    #[must_use]
    pub fn fractional(&self) -> &BTreeSet<ExtKey> {
        &self.fractional
    }

    /// Whether the preferred source of an item is a purchase.
    fn is_bought(&self, node: &NodeKey) -> bool {
        self.bought.contains(node)
    }

    /// Returns the group of an item at a site. Absent means that it has no source.
    #[must_use]
    pub fn group(&self, node: &NodeKey) -> Option<ItemGroup> {
        self.groups.get(node).copied()
    }
}

/// What one setting changed for the items of one group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemChange {
    /// The key of the setting.
    pub setting: &'static str,
    /// The group of the items.
    pub group: ItemGroup,
    /// Items at a site to which the setting can apply.
    pub items: u32,
    /// Items at a site with another value than before.
    pub changed: u32,
    /// Items at a site that keep their planning method.
    pub not_possible: u32,
    /// Average of the stored values. Absent without a value.
    ///
    /// An item with several values counts with their mean, for example a job with several
    /// BOM lines.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub average_before: Option<Decimal>,
    /// Average of the changed values. Absent without a value.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub average_after: Option<Decimal>,
}

/// Sums of one group for an [ItemChange].
#[derive(Debug, Default)]
struct Sums {
    items: u32,
    changed: u32,
    not_possible: u32,
    /// Items with a number.
    numbers: u32,
    before: Decimal,
    after: Decimal,
}

/// The own change of one item for a setting.
#[derive(Debug, Clone, Copy)]
struct Own<T> {
    /// Absent if another setting of the entry replaces the change of the group.
    change: Option<Change<T>>,
    used: bool,
}

/// The entries of single items of a policy.
struct Entries<'a>(BTreeMap<NodeKey, &'a ItemEntry>);

impl<'a> Entries<'a> {
    /// Finds the item of each entry by its number.
    fn new(settings: &'a ItemSettings, snapshot: &PlanningSnapshot) -> Result<Self, SimError> {
        let mut open: BTreeMap<_, _> = settings
            .items
            .iter()
            .map(|entry| (format!("{}\0{}", entry.item, entry.site), entry))
            .collect();
        let mut found = BTreeMap::new();
        for row in &snapshot.policies {
            if let Some(entry) = open.remove(&row.durable_key) {
                found.insert(place(&row.item_id, &row.site_location_id), entry);
            }
        }
        match open.keys().next() {
            Some(name) => Err(error::invalid_start(format!(
                "item {} has no planning policy",
                name.replace('\0', " at ")
            ))),
            None => Ok(Self(found)),
        }
    }

    /// Returns the own changes of one setting.
    fn of<T>(&self, read: impl Fn(&ItemEntry) -> Option<Change<T>>) -> BTreeMap<NodeKey, Own<T>> {
        self.without_group(read, |_| false)
    }

    /// Does the same, and the items that fit get no change of their group.
    fn without_group<T>(
        &self,
        read: impl Fn(&ItemEntry) -> Option<Change<T>>,
        fits: impl Fn(&ItemEntry) -> bool,
    ) -> BTreeMap<NodeKey, Own<T>> {
        let rows = self.0.iter().filter_map(|(node, entry)| {
            let change = read(entry);
            let used = false;
            (change.is_some() || fits(entry)).then(|| (node.clone(), Own { change, used }))
        });
        rows.collect()
    }

    fn name(&self, node: &NodeKey) -> String {
        let entry = self.0.get(node);
        entry.map_or_else(String::new, |row| format!("{} at {}", row.item, row.site))
    }
}

/// The changes of one setting and what they did.
struct Setting<'a, T> {
    key: &'static str,
    changes: Option<&'a ByGroup<Change<T>>>,
    /// They win over the changes of the groups.
    own: BTreeMap<NodeKey, Own<T>>,
    groups: BTreeMap<ItemGroup, Sums>,
}

fn mean(sum: Decimal, count: usize) -> Result<Decimal, SimError> {
    in_range(sum.checked_div(count.into()))
}

fn sum(values: impl IntoIterator<Item = Decimal>) -> Result<Decimal, SimError> {
    let mut values = values.into_iter();
    in_range(values.try_fold(Decimal::ZERO, |sum, value| sum.checked_add(value)))
}

impl<'a, T: Copy> Setting<'a, T> {
    /// Returns nothing if the policy does not have the setting.
    fn new(
        key: &'static str,
        changes: &'a ItemChanges<T>,
        own: BTreeMap<NodeKey, Own<T>>,
    ) -> Option<Self> {
        let changes = changes.as_ref();
        if changes.is_none() && own.values().all(|own| own.change.is_none()) {
            return None;
        }
        let groups = ItemGroup::ALL.into_iter().filter(|group| {
            Self::is_possible(key, *group)
                && changes.is_some_and(|changes| changes.get(*group).is_some())
        });
        Some(Self {
            key,
            changes,
            own,
            groups: groups.map(|group| (group, Sums::default())).collect(),
        })
    }

    fn is_possible(key: &str, group: ItemGroup) -> bool {
        let setting = registry::setting(Place::ItemSettings, key);
        setting.is_some_and(|setting| setting.group_fault(group).is_none())
    }

    fn change(&self, node: &NodeKey, group: Option<ItemGroup>) -> Option<(ItemGroup, Change<T>)> {
        let group = group.filter(|group| Self::is_possible(self.key, *group))?;
        let change = match self.own.get(node) {
            Some(own) => own.change,
            None => self.changes.and_then(|changes| changes.get(group)).copied(),
        };
        Some((group, change?))
    }

    /// Counts one item at a site with its values before and after the change.
    fn count(
        &mut self,
        node: &NodeKey,
        group: ItemGroup,
        values: &[(Decimal, Decimal)],
    ) -> Result<(), SimError> {
        if let Some(own) = self.own.get_mut(node) {
            own.used = true;
        }
        let sums = self.groups.entry(group).or_default();
        sums.items += 1;
        sums.changed += u32::from(values.iter().any(|(before, after)| before != after));
        if !values.is_empty() {
            sums.numbers += 1;
            let before = mean(sum(values.iter().map(|row| row.0))?, values.len())?;
            let after = mean(sum(values.iter().map(|row| row.1))?, values.len())?;
            sums.before = in_range(sums.before.checked_add(before))?;
            sums.after = in_range(sums.after.checked_add(after))?;
        }
        Ok(())
    }

    /// Adds the rows of the groups. Refuses a change of an item that cannot have it.
    fn finish(self, entries: &Entries<'_>, rows: &mut Vec<ItemChange>) -> Result<(), SimError> {
        let unused = |(_, own): &(&NodeKey, &Own<T>)| own.change.is_some() && !own.used;
        if let Some((node, _)) = self.own.iter().find(unused) {
            let label = registry::setting(Place::ItemSettings, self.key);
            let label = label.map_or(self.key, |row| row.label);
            let name = entries.name(node);
            return Err(error::invalid_start(format!(
                "{label} has no effect on item {name}"
            )));
        }
        for (group, sums) in self.groups {
            let average = |sum| -> Result<_, SimError> {
                Ok(if sums.numbers > 0 {
                    let count = usize::try_from(sums.numbers).unwrap_or(usize::MAX);
                    Some(round_quantity(mean(sum, count)?).normalize())
                } else {
                    None
                })
            };
            rows.push(ItemChange {
                setting: self.key,
                group,
                items: sums.items,
                changed: sums.changed,
                not_possible: sums.not_possible,
                average_before: average(sums.before)?,
                average_after: average(sums.after)?,
            });
        }
        Ok(())
    }
}

/// Returns a stored number plus or minus a percent, not below zero and not rounded.
fn plus_percent(stored: Decimal, percent: Decimal) -> Result<Decimal, SimError> {
    let factor = in_range(Decimal::ONE_HUNDRED.checked_add(percent))?;
    let changed = in_range(stored.checked_mul(factor))? / Decimal::ONE_HUNDRED;
    Ok(changed.max(Decimal::ZERO))
}

/// Changes a quantity. A percent of a whole quantity gives a whole one, rounded up.
fn quantity(stored: Decimal, change: Change<Decimal>) -> Result<Decimal, SimError> {
    Ok(match change {
        Change::Set(value) => value,
        Change::Percent(percent) => {
            let changed = plus_percent(stored, percent)?;
            if stored.fract().is_zero() {
                changed.ceil().normalize()
            } else {
                round_quantity(changed)
            }
        }
    })
}

/// Changes a yield or an allowance, which stays a number with decimal places.
fn rate(stored: Decimal, change: Change<Decimal>) -> Result<Decimal, SimError> {
    Ok(match change {
        Change::Set(value) => value,
        Change::Percent(percent) => round_quantity(plus_percent(stored, percent)?),
    })
}

/// The key of a setting, its changes of the groups and its own changes of single items.
type Parts<'a, T> = (&'static str, &'a ItemChanges<T>, BTreeMap<NodeKey, Own<T>>);

/// The policies of a snapshot with their items and groups.
struct Items<'a> {
    policies: &'a mut [ItemPlanningPolicy],
    /// One entry for each policy.
    places: Vec<(NodeKey, Option<ItemGroup>)>,
}

impl Items<'_> {
    /// Changes one number of each policy that has it.
    ///
    /// `edit` returns the number before and after, or nothing if the setting does not
    /// apply to the policy.
    fn change<T: Copy>(
        &mut self,
        (key, changes, own): Parts<'_, T>,
        (entries, rows): (&Entries<'_>, &mut Vec<ItemChange>),
        mut edit: impl FnMut(
            &mut ItemPlanningPolicy,
            &NodeKey,
            Change<T>,
        ) -> Result<Option<(Decimal, Decimal)>, SimError>,
    ) -> Result<(), SimError> {
        let Some(mut setting) = Setting::new(key, changes, own) else {
            return Ok(());
        };
        for (policy, (node, group)) in self.policies.iter_mut().zip(&self.places) {
            let Some((group, change)) = setting.change(node, *group) else {
                continue;
            };
            let values = match edit(policy, node, change) {
                Ok(None) => continue,
                Ok(Some(values)) => setting.count(node, group, &[values]),
                Err(error) => Err(error),
            };
            values.map_err(|error| of_item(key, &policy.durable_key, &error))?;
        }
        setting.finish(entries, rows)
    }
}

/// Names the setting and the item of an error.
fn of_item(key: &str, durable_key: &str, error: &SimError) -> SimError {
    let label = registry::setting(Place::ItemSettings, key).map_or(key, |row| row.label);
    let item = durable_key.replace('\0', " at ");
    // A backtrace can follow in the next lines.
    let error = error.to_string();
    let reason = error.lines().next().unwrap_or_default();
    error::invalid_start(format!("{label} cannot change item {item}: {reason}"))
}

/// Applies the item settings of a policy and returns what they changed.
///
/// The inputs already have the changes of their condition. The combined days of the policy
/// must be in its settings, because they replace the period of some items.
///
/// An entry of a single item wins over its group, for each setting alone. Its order period also
/// wins over the combined days of the policy.
///
/// The settings act in a fixed order. First come the yield, the allowance and the forecast,
/// then the safety stock, the period and the planning method. The order quantity, the
/// reorder point and the maximum follow, so they also change calculated values. The answer
/// has the order of the settings list.
///
/// # Errors
///
/// Returns an error if a changed value is outside the numbers of MRP, if one BOM
/// revision needs two different allowances, or if an entry names an unknown item or a
/// setting without an effect on it.
pub fn apply(
    inputs: &mut PlanningInputs,
    policy: &Policy,
    context: &ItemContext,
    demand: &AverageDemand,
) -> Result<Vec<ItemChange>, SimError> {
    let settings = &policy.item_settings;
    let mut rows = Vec::new();
    if settings.is_empty() {
        return Ok(rows);
    }
    let entries = Entries::new(settings, &inputs.snapshot)?;
    let own = entries.of(|entry| entry.planned_yield_pct);
    let changes = (&settings.planned_yield_pct, own);
    change_yields(inputs, changes, context, (&entries, &mut rows))?;
    let own = entries.of(|entry| entry.scrap_allowance_pct);
    let changes = (&settings.scrap_allowance_pct, own);
    change_allowances(inputs, changes, context, (&entries, &mut rows))?;
    let own = entries.of(|entry| entry.forecast_qty);
    let changes = (&settings.forecast_qty, own);
    change_forecasts(inputs, changes, context, (&entries, &mut rows))?;

    let snapshot = &mut inputs.snapshot;
    let mut replaced = BTreeSet::new();
    if matches!(policy.combine_days, Some(CombineDays::Days(_))) {
        let only_made = OnlyMade::new(&snapshot.sources);
        let items = snapshot.policies.iter();
        let items = items.filter(|row| only_made.replaces_period(row));
        replaced.extend(items.map(|row| place(&row.item_id, &row.site_location_id)));
    }
    let methods = entries.of(|entry| entry.planning_method);
    let purchases = if settings.planning_method.is_some() || !methods.is_empty() {
        purchases(snapshot, context)?
    } else {
        BTreeMap::new()
    };
    let places = snapshot.policies.iter().map(|row| {
        let node = place(&row.item_id, &row.site_location_id);
        let group = context.group(&node);
        (node, group)
    });
    let mut items = Items {
        places: places.collect(),
        policies: &mut snapshot.policies,
    };
    // One form of the safety stock replaces the other form of the group.
    let own = entries.without_group(
        |entry| entry.safety_stock_qty,
        |entry| entry.safety_stock_days.is_some(),
    );
    let stock = ("safety_stock_qty", &settings.safety_stock_qty, own);
    items.change(stock, (&entries, &mut rows), |row, _, change| {
        edit_stock(row, |stored| quantity(stored, change))
    })?;
    let own = entries.without_group(
        |entry| entry.safety_stock_days,
        |entry| entry.safety_stock_qty.is_some(),
    );
    let stock = ("safety_stock_days", &settings.safety_stock_days, own);
    items.change(stock, (&entries, &mut rows), |row, node, change| {
        edit_stock(row, |stored| match change {
            Change::Set(days) => demand.units(node, days.into()),
            Change::Percent(_) => Ok(stored),
        })
    })?;
    let own = entries.of(|entry| entry.order_period_days);
    // Only an entry also wins over the combined days of the policy.
    replaced.retain(|node| !own.contains_key(node));
    let period = ("order_period_days", &settings.order_period_days, own);
    items.change(period, (&entries, &mut rows), |row, node, change| {
        if row.phantom || !row.mrp_enabled() || replaced.contains(node) {
            return Ok(None);
        }
        let days = match row.lot_sizing_rule {
            LotSizingRule::Poq => row.period_order_days.as_mut(),
            LotSizingRule::L4l => Some(&mut row.combine_days),
            LotSizingRule::Foq | LotSizingRule::MinMax => None,
        };
        Ok(days.map(|days| {
            // Zero stays zero. Every other period has at least one day.
            let least = u32::from(*days > 0);
            let before = std::mem::replace(days, change.days(*days).max(least));
            (before.into(), (*days).into())
        }))
    })?;
    let methods = (&settings.planning_method, methods);
    let replan_days = policy.replan_days;
    use_reorder_points(
        &mut items,
        methods,
        (demand, &purchases, replan_days),
        (&entries, &mut rows),
    )?;
    let own = entries.of(|entry| entry.fixed_order_qty);
    let fixed = ("fixed_order_qty", &settings.fixed_order_qty, own);
    items.change(fixed, (&entries, &mut rows), |row, _, change| {
        let used = row.replenishes_stock() && row.lot_sizing_rule == LotSizingRule::Foq;
        edit_optional(row.fixed_order_qty.as_mut().filter(|_| used), change)
    })?;
    let own = entries.of(|entry| entry.reorder_point_qty);
    let point = ("reorder_point_qty", &settings.reorder_point_qty, own);
    items.change(point, (&entries, &mut rows), |row, _, change| {
        let used = row.replenishes_stock() && row.planning_method == PlanningMethod::Rop;
        edit_optional(row.reorder_point_qty.as_mut().filter(|_| used), change)
    })?;
    let own = entries.of(|entry| entry.max_stock_qty);
    let maximum = ("max_stock_qty", &settings.max_stock_qty, own);
    items.change(maximum, (&entries, &mut rows), |row, _, change| {
        let used = row.replenishes_stock() && row.lot_sizing_rule == LotSizingRule::MinMax;
        edit_optional(row.max_stock_qty.as_mut().filter(|_| used), change)
    })?;
    let sources = snapshot.sources.iter();
    let bought = sources.filter(|row| row.active && row.source_type == SourceType::Buy);
    let bought: BTreeSet<_> = bought
        .map(|row| place(&row.item_id, &row.site_location_id))
        .collect();
    let own = entries.of(|entry| entry.order_early_days);
    let early = ("order_early_days", &settings.order_early_days, own);
    items.change(early, (&entries, &mut rows), |row, node, change| {
        if row.phantom || !row.mrp_enabled() || !bought.contains(node) {
            return Ok(None);
        }
        let days = change.days(row.order_early_days);
        let before = std::mem::replace(&mut row.order_early_days, days);
        Ok(Some((before.into(), days.into())))
    })?;
    let keys = settings.keys();
    rows.sort_by_key(|row| (keys.iter().position(|key| *key == row.setting), row.group));
    Ok(rows)
}

fn edit_stock(
    row: &mut ItemPlanningPolicy,
    changed: impl FnOnce(Decimal) -> Result<Decimal, SimError>,
) -> Result<Option<(Decimal, Decimal)>, SimError> {
    if !row.replenishes_stock() {
        return Ok(None);
    }
    let before = row.safety_stock_qty;
    row.safety_stock_qty = changed(before)?;
    Ok(Some((before, row.safety_stock_qty)))
}

fn edit_optional(
    stored: Option<&mut Decimal>,
    change: Change<Decimal>,
) -> Result<Option<(Decimal, Decimal)>, SimError> {
    let Some(stored) = stored else {
        return Ok(None);
    };
    let before = *stored;
    *stored = quantity(before, change)?;
    Ok(Some((before, *stored)))
}

/// Active make sources of the items that the site really makes, with their group.
fn makes<'a>(
    snapshot: &'a PlanningSnapshot,
    context: &ItemContext,
) -> impl Iterator<Item = (&'a ItemSource, NodeKey, ItemGroup)> {
    let sources = snapshot.sources.iter();
    let sources = sources.filter(|row| row.active && row.source_type == SourceType::Make);
    sources.filter_map(|row| {
        let node = place(&row.item_id, &row.site_location_id);
        let group = context.group(&node)?;
        Some((row, node, group))
    })
}

fn change_yields(
    inputs: &mut PlanningInputs,
    (changes, own): (&ItemChanges<Decimal>, BTreeMap<NodeKey, Own<Decimal>>),
    context: &ItemContext,
    (entries, rows): (&Entries<'_>, &mut Vec<ItemChange>),
) -> Result<(), SimError> {
    let Some(mut setting) = Setting::new("planned_yield_pct", changes, own) else {
        return Ok(());
    };
    let snapshot = &mut inputs.snapshot;
    let phantoms = snapshot.policies.iter().filter(|row| row.phantom);
    let phantoms: BTreeSet<_> = phantoms
        .map(|row| place(&row.item_id, &row.site_location_id))
        .collect();
    let mut yields = BTreeMap::new();
    let mut items = BTreeMap::<_, Vec<_>>::new();
    for (source, node, group) in makes(snapshot, context) {
        if phantoms.contains(&node) {
            continue;
        }
        if let Some((group, change)) = setting.change(&node, Some(group)) {
            let before = source.item_yield();
            let after = rate(before, change)?.min(Decimal::ONE_HUNDRED);
            yields.insert(source.id.clone(), after);
            items
                .entry((node, group))
                .or_default()
                .push((before, after));
        }
    }
    for source in &mut snapshot.sources {
        if let Some(changed) = yields.get(&source.id) {
            let count = snapshot
                .capacity
                .as_ref()
                .and_then(|c| {
                    source
                        .bom_revision_id
                        .as_ref()
                        .and_then(|id| c.routes.get(id))
                })
                .map_or(source.operation_yields.len(), Vec::len);
            source.operation_yields = vec![Decimal::ONE_HUNDRED; count.saturating_sub(1)];
            source.operation_yields.push(*changed);
        }
    }
    for ((node, group), values) in &items {
        setting.count(node, *group, values)?;
    }
    setting.finish(entries, rows)
}

fn change_allowances(
    inputs: &mut PlanningInputs,
    (changes, own): (&ItemChanges<Decimal>, BTreeMap<NodeKey, Own<Decimal>>),
    context: &ItemContext,
    (entries, rows): (&Entries<'_>, &mut Vec<ItemChange>),
) -> Result<(), SimError> {
    let Some(mut setting) = Setting::new("scrap_allowance_pct", changes, own) else {
        return Ok(());
    };
    let snapshot = &mut inputs.snapshot;
    // Several items can share one revision, and one item can have several revisions.
    let mut parents = BTreeMap::<_, BTreeSet<_>>::new();
    let mut revisions = BTreeMap::<_, BTreeSet<_>>::new();
    for (source, node, group) in makes(snapshot, context) {
        if let Some(revision) = &source.bom_revision_id {
            let items = revisions.entry(revision.clone()).or_default();
            items.insert((node.clone(), group));
            let items = parents.entry((node, group)).or_default();
            items.insert(revision.clone());
        }
    }
    let mut values = BTreeMap::<ExtKey, Vec<_>>::new();
    for bom in &mut snapshot.boms {
        let Some(items) = revisions.get(&bom.id) else {
            continue;
        };
        let changes = items.iter();
        let mut changes = changes.map(|(node, group)| setting.change(node, Some(*group)));
        let change = changes.next().flatten().map(|(_, change)| change);
        if changes.any(|other| other.map(|(_, change)| change) != change) {
            return Err(error::invalid_start(format!(
                "BOM revision {} makes several items, so all of them need the same \
                 scrap allowance",
                bom.id.0
            )));
        }
        let Some(change) = change else { continue };
        let site = &bom.site_location_id;
        // The loss of a made part is its own scrap, so its line keeps the stored value.
        let lines = bom.components.iter_mut().filter(|line| {
            let part = place(&line.component_item_id, site);
            !is_made(context.group(&part))
        });
        for line in lines {
            let before = (Decimal::from(10000) / line.component_yield_pct - Decimal::ONE_HUNDRED)
                .round_dp(5);
            let after = rate(before, change)?;
            // A stored allowance that stays the same keeps its form.
            if after != before {
                line.component_yield_pct =
                    (Decimal::from(10000) / (Decimal::ONE_HUNDRED + after)).round_dp(6);
            }
            let lines = values.entry(bom.id.clone()).or_default();
            lines.push((before, after));
        }
    }
    for ((node, group), revisions) in &parents {
        let lines = revisions.iter().filter_map(|id| values.get(id));
        let lines: Vec<_> = lines.flatten().copied().collect();
        if !lines.is_empty() {
            setting.count(node, *group, &lines)?;
        }
    }
    setting.finish(entries, rows)
}

/// Returns the forecast of a bucket that the planner of a policy assumes.
///
/// A value outside the numbers of MRP fails the case, so the stored one stays here.
pub(crate) fn planned_forecast(
    bucket: &DemandOccurrence,
    policy: &Policy,
    context: &ItemContext,
) -> Decimal {
    let group = context.group(&place(&bucket.node.item_id, &bucket.node.site_location_id));
    let changes = policy.item_settings.forecast_qty.as_ref().zip(group);
    let change = changes.and_then(|(changes, group)| changes.get(group));
    let changed = change.map(|change| quantity(bucket.quantity, *change));
    changed.and_then(Result::ok).unwrap_or(bucket.quantity)
}

fn change_forecasts(
    inputs: &mut PlanningInputs,
    (changes, own): (&ItemChanges<Decimal>, BTreeMap<NodeKey, Own<Decimal>>),
    context: &ItemContext,
    (entries, rows): (&Entries<'_>, &mut Vec<ItemChange>),
) -> Result<(), SimError> {
    let Some(mut setting) = Setting::new("forecast_qty", changes, own) else {
        return Ok(());
    };
    let mut items = BTreeMap::<_, Vec<_>>::new();
    for row in &mut inputs.forecasts {
        let node = place(&row.node.item_id, &row.node.site_location_id);
        if let Some((group, change)) = setting.change(&node, context.group(&node)) {
            let before = row.quantity;
            row.quantity = quantity(before, change).map_err(|error| {
                let mut items = inputs.snapshot.policies.iter();
                let item = items.find(|item| {
                    item.item_id == node.item_id && item.site_location_id == node.site_location_id
                });
                let name = item.map_or(node.item_id.0.as_str(), |item| &item.durable_key);
                of_item("forecast_qty", name, &error)
            })?;
            let values = items.entry((node, group)).or_default();
            values.push((before, row.quantity));
        }
    }
    for ((node, group), values) in &items {
        setting.count(node, *group, values)?;
    }
    setting.finish(entries, rows)
}

/// A purchase of an item from its preferred source.
struct Purchase {
    source: ItemSource,
    /// Calendar days until the goods are usable.
    lead_days: u64,
}

/// Returns the first purchase source and the longest lead time of each purchased item.
///
/// The priorities already have the choice of the vendor.
/// The lead time has goods processing in it. It is the longest one of an order on each of
/// the first days of the run, so a weekend counts.
fn purchases(
    snapshot: &PlanningSnapshot,
    context: &ItemContext,
) -> Result<BTreeMap<NodeKey, Purchase>, SimError> {
    let calendars = CalendarIndex::new(snapshot)?;
    let sources = first_sources(snapshot, |source| source.source_type == SourceType::Buy);
    let mut found = BTreeMap::new();
    for row in &snapshot.policies {
        let node = place(&row.item_id, &row.site_location_id);
        let source = sources.get(&node).copied();
        let Some(source) = source.filter(|_| context.is_bought(&node)) else {
            continue;
        };
        let processing = row.gr_processing_days;
        let lead_days = own_days(&calendars, source, processing, snapshot.snapshot_date)?;
        let source = source.clone();
        found.insert(node, Purchase { source, lead_days });
    }
    Ok(found)
}

/// Whether an item that MRP plans by need can have a reorder point.
///
/// MRP orders at a reorder point only for the common pool.
fn can_reorder(row: &ItemPlanningPolicy, demand: &AverageDemand, node: &NodeKey) -> bool {
    row.mrp_enabled() && !row.pool_isolated && demand.is_only_common(node)
}

/// Plans purchased items at a reorder point in place of their dated needs.
///
/// Stored values win, and only a missing one is calculated.
fn use_reorder_points(
    items: &mut Items<'_>,
    (changes, own): (
        &ItemChanges<PlanningChoice>,
        BTreeMap<NodeKey, Own<PlanningChoice>>,
    ),
    (demand, purchases, replan_days): (&AverageDemand, &BTreeMap<NodeKey, Purchase>, u32),
    (entries, rows): (&Entries<'_>, &mut Vec<ItemChange>),
) -> Result<(), SimError> {
    let Some(mut setting) = Setting::new("planning_method", changes, own) else {
        return Ok(());
    };
    for (row, (node, group)) in items.policies.iter_mut().zip(&items.places) {
        let Some((group, _)) = setting.change(node, *group) else {
            continue;
        };
        let Some(purchase) = purchases.get(node).filter(|_| row.replenishes_stock()) else {
            continue;
        };
        setting.count(node, group, &[])?;
        let sums = setting.groups.entry(group).or_default();
        if row.planning_method == PlanningMethod::Rop {
            continue;
        }
        if !can_reorder(row, demand, node) {
            sums.not_possible += 1;
            continue;
        }
        sums.changed += 1;
        let values = reorder_values(row, node, demand, purchase, replan_days);
        let (point, fixed) =
            values.map_err(|error| of_item("planning_method", &row.durable_key, &error))?;
        row.planning_method = PlanningMethod::Rop;
        row.lot_sizing_rule = LotSizingRule::Foq;
        row.reorder_point_qty = Some(point);
        row.fixed_order_qty = Some(fixed);
        // A fixed quantity does not use the maximum, but MRP compares it with the point.
        row.max_stock_qty = None;
    }
    setting.finish(entries, rows)
}

/// Returns the reorder point and the order quantity of an item.
fn reorder_values(
    row: &ItemPlanningPolicy,
    node: &NodeKey,
    demand: &AverageDemand,
    purchase: &Purchase,
    replan_days: u32,
) -> Result<(Decimal, Decimal), SimError> {
    let point = match row.reorder_point_qty {
        Some(stored) => stored,
        None => {
            let days = purchase.lead_days + u64::from(replan_days);
            let units = demand.units(node, days)?;
            let point = in_range(units.checked_add(row.safety_stock_qty))?;
            if demand.is_whole(&node.item_id) {
                round_up(point)
            } else {
                point
            }
        }
    };
    let fixed = match row.fixed_order_qty {
        Some(stored) => stored,
        None => {
            let period = match row.lot_sizing_rule {
                LotSizingRule::Poq => row.period_order_days,
                LotSizingRule::L4l => Some(row.combine_days),
                LotSizingRule::Foq | LotSizingRule::MinMax => None,
            };
            // One day only joins the needs of a day, so it is no period.
            let period = period.filter(|days| *days > 1).unwrap_or(DEFAULT_PERIOD);
            // MRP orders this quantity once in each run. With the use of only one interval,
            // the stock never comes back to the reorder point.
            let period = period.max(replan_days.saturating_mul(2));
            // MRP refuses a quantity of zero, and a very small demand can round to it.
            let units = demand.units(node, period.into())?;
            let least = if row.whole_units {
                Decimal::ONE
            } else {
                Decimal::new(1, 6)
            };
            let units = units.max(least);
            let bounds = lot_sizing::validate(&purchase.source)?;
            let lot = bounds.split_total(StartQty::new(units))?;
            lot.start.normalize()
        }
    };
    Ok((point, fixed))
}

/// Returns the items whose orders need more units than the average demand says.
///
/// An order of an item with whole units rounds its starts and its part needs up, but the
/// average demand is exact. The difference is below one unit for each order, so it only
/// matters for small orders. The stored values count with the changes of the policy.
fn rounded_needs(
    snapshot: &PlanningSnapshot,
    context: &ItemContext,
    demand: &AverageDemand,
    own: &ItemSettings,
) -> BTreeSet<NodeKey> {
    let mut found = BTreeSet::new();
    let whole = snapshot.whole_items();
    if whole.is_empty() || own.safety_stock_days.is_none() && own.planning_method.is_none() {
        return found;
    }
    let phantoms = snapshot.policies.iter().filter(|row| row.phantom);
    let phantoms: BTreeSet<_> = phantoms
        .map(|row| place(&row.item_id, &row.site_location_id))
        .collect();
    let sources: BTreeMap<_, _> = snapshot.sources.iter().map(|s| (&s.id, s)).collect();
    let boms: BTreeMap<_, _> = snapshot.boms.iter().map(|bom| (&bom.id, bom)).collect();
    // The start already refused a value that is too large.
    let changed = |changes: &ItemChanges<Decimal>, group: Option<ItemGroup>, stored: Decimal| {
        let change = changes.as_ref().zip(group);
        let change = change.and_then(|(changes, group)| changes.get(group));
        change.map_or(stored, |change| rate(stored, *change).unwrap_or(stored))
    };
    // Every item comes before its parts.
    for (node, supply) in context.supplies() {
        if !demand.is_needed(node) {
            continue;
        }
        let more_needs = found.contains(node);
        if let Supply::Transfer { origin } = supply
            && more_needs
        {
            found.insert(origin.clone());
        }
        let source = context.preferred.get(node).and_then(|id| sources.get(id));
        let source = source.filter(|_| matches!(supply, Supply::Make { .. }));
        let Some(source) = source else { continue };
        let Some(bom) = source.bom_revision_id.as_ref().and_then(|id| boms.get(id)) else {
            continue;
        };
        let group = context.group(node);
        let yield_pct = if phantoms.contains(node) {
            source.item_yield()
        } else {
            changed(&own.planned_yield_pct, group, source.item_yield())
        };
        let loss = yield_pct < Decimal::ONE_HUNDRED;
        let more_starts = more_needs || loss && whole.contains(&node.item_id);
        for line in &bom.components {
            let item = &line.component_item_id;
            let part = place(item, &node.site_location_id);
            let stored = (Decimal::from(10000) / line.component_yield_pct - Decimal::ONE_HUNDRED)
                .round_dp(5);
            // As in change_allowances, the line of a made part keeps its stored value.
            let allowance = if is_made(context.group(&part)) {
                stored
            } else {
                changed(&own.scrap_allowance_pct, group, stored)
            };
            let exact = !loss && allowance.is_zero() && !context.fractional.contains(item);
            if more_starts || whole.contains(item) && !exact {
                found.insert(part);
            }
        }
    }
    found
}

/// Why a change of these rows did nothing.
fn no_effect(key: &str, rows: &[&ItemChange]) -> &'static str {
    let zero = |average: Option<Decimal>| average.is_none_or(|value| value.is_zero());
    match key {
        _ if rows.iter().all(|row| row.items == 0) => match key {
            "safety_stock_qty" | "safety_stock_days" => "because MRP plans no such item",
            "order_period_days" => {
                "because no item has one that the combined days of the policy do not replace"
            }
            "order_early_days" => "because MRP buys no item for a dated need",
            "planned_yield_pct" => "because nobody makes such an item",
            "planning_method" => "because no item has a purchase as its preferred source",
            _ => "because no item has one",
        },
        "planning_method" => {
            "because each item has no demand, has its own demand pool or already has a reorder point"
        }
        _ if rows.iter().all(|row| zero(row.average_before)) => "because all values are 0",
        _ => "because the new values are equal to the stored ones",
    }
}

/// Returns the groups of each change of one policy. One change for all items has them all.
fn changed_groups(policy: &Policy) -> Vec<(&'static str, Vec<ItemGroup>, bool)> {
    let mut found = Vec::new();
    for (key, groups) in policy.item_settings.groups() {
        match groups {
            None => found.push((key, ItemGroup::ALL.to_vec(), true)),
            Some(groups) => {
                let one = groups.into_iter().map(|group| (key, vec![group], false));
                found.extend(one);
            }
        }
    }
    found
}

/// Warns about each change that changes no item in every condition.
fn unused(settings: &RunSettings, cases: &[CaseStart], warnings: &mut Vec<String>) {
    // The texts of the policies for the same change, and all policies that have it.
    let mut found = BTreeMap::<_, (Vec<(usize, &str)>, usize)>::new();
    for (index, policy) in settings.policies.iter().enumerate() {
        let first = cases.partition_point(|start| start.case.policy < index);
        let of_policy = cases[first..]
            .iter()
            .take_while(|start| start.case.policy == index);
        // Without a row the case failed before the change.
        let of_policy = of_policy.filter(|start| !start.item_changes.is_empty());
        let rows: Vec<_> = of_policy.flat_map(|start| &start.item_changes).collect();
        if rows.is_empty() {
            continue;
        }
        for (key, groups, all) in changed_groups(policy) {
            let of_change = |row: &&&ItemChange| row.setting == key && groups.contains(&row.group);
            let rows: Vec<_> = rows.iter().filter(of_change).copied().collect();
            let place = if all { None } else { groups.first().copied() };
            let (texts, policies) = found.entry((key, place)).or_default();
            *policies += 1;
            if rows.iter().all(|row| row.changed == 0) {
                texts.push((index, no_effect(key, &rows)));
            }
        }
    }
    for ((key, group), (texts, policies)) in found {
        let label = registry::setting(Place::ItemSettings, key).map_or(key, |row| row.label);
        let group = group.map(|group| format!(" for {}", group.plural()));
        let group = group.unwrap_or_default();
        let all = texts.len() == policies;
        for (index, reason) in texts {
            let policy = &settings.policies[index].name;
            let start = if all {
                String::new()
            } else {
                format!("Policy {policy}: ")
            };
            warnings.push(format!("{start}{label}{group} changes no item, {reason}."));
        }
    }
}

/// Returns the warnings about item settings without the expected effect.
///
/// The arguments are those of the start data.
#[must_use]
pub fn warnings(
    settings: &RunSettings,
    cases: &[CaseStart],
    bases: &[Arc<PlanningInputs>],
    conditions: &[ConditionStart],
    context: &ItemContext,
) -> Vec<String> {
    let mut policies = settings.policies.iter();
    let used = policies.any(|policy| !policy.item_settings.is_empty());
    // The stored items and the sales are the same in every extraction.
    let (Some(base), Some(condition), true) = (bases.first(), conditions.first(), used) else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    unused(settings, cases, &mut warnings);
    let demand = &condition.demand;
    let no_multiple = base.snapshot.sources.iter().filter(|row| {
        row.active && row.source_type == SourceType::Make && row.order_multiple.is_none()
    });
    let no_multiple: BTreeSet<_> = no_multiple
        .map(|row| place(&row.item_id, &row.site_location_id))
        .collect();
    let rows = cases.iter().flat_map(|start| {
        let rows = start.item_changes.iter();
        rows.map(|row| (start.case.policy, row))
    });
    let safety_stocks = rows.filter(|(_, row)| {
        row.changed > 0 && ["safety_stock_qty", "safety_stock_days"].contains(&row.setting)
    });
    let safety_stocks: BTreeSet<_> = safety_stocks
        .map(|(policy, row)| (policy, row.group))
        .collect();
    let rounded: Vec<_> = settings
        .policies
        .iter()
        .map(|policy| rounded_needs(&base.snapshot, context, demand, &policy.item_settings))
        .collect();
    let [mut fenced, mut ignored, mut kept, mut parts, mut low] = [const { BTreeSet::new() }; 5];
    let items = base.snapshot.policies.iter();
    for row in items.filter(|row| row.replenishes_stock()) {
        let node = place(&row.item_id, &row.site_location_id);
        let Some(group) = context.group(&node) else {
            continue;
        };
        let name = row.durable_key.replace('\0', " at ");
        if row.planning_time_fence_days > 0 {
            fenced.insert(name.clone());
        }
        for (index, policy) in settings.policies.iter().enumerate() {
            let own = &policy.item_settings;
            let reorders = row.planning_method == PlanningMethod::Rop
                || changes(&own.planning_method, group)
                    && context.is_bought(&node)
                    && can_reorder(row, demand, &node);
            // The change of a single item says nothing about its group.
            let stock = safety_stocks.contains(&(index, group))
                && (changes(&own.safety_stock_qty, group)
                    || changes(&own.safety_stock_days, group));
            if reorders && changes(&own.order_early_days, group) {
                ignored.insert(name.clone());
            }
            let kept_point =
                row.reorder_point_qty.is_some() && !changes(&own.reorder_point_qty, group);
            if reorders && stock && kept_point {
                kept.insert(name.clone());
            }
            if changes(&own.planned_yield_pct, group)
                && !row.whole_units
                && no_multiple.contains(&node)
                && demand.is_whole(&node.item_id)
            {
                parts.insert(name.clone());
            }
            let days = own.safety_stock_days.as_ref();
            let days = days.and_then(|changes| changes.get(group));
            let calculated = matches!(days, Some(Change::Set(1..)))
                || reorders
                    && row.planning_method != PlanningMethod::Rop
                    && (row.reorder_point_qty.is_none() || row.fixed_order_qty.is_none());
            if calculated && row.whole_units && rounded[index].contains(&node) {
                low.insert(name.clone());
            }
        }
    }
    let label = |key| registry::setting(Place::ItemSettings, key).map_or(key, |row| row.label);
    let too_low = "can get a calculated safety stock, reorder point or order quantity that is too \
                   low, because each small order rounds its part need up to whole units and the \
                   average demand does not count this";
    let texts = [
        (
            fenced,
            "has a planning time fence, so MRP orders nothing new before its end",
            "have a planning time fence, so MRP orders nothing new before its end",
        ),
        (
            ignored,
            "has a reorder point, so {early} has no effect on it. Use a safety stock",
            "have a reorder point, so {early} has no effect on them. Use a safety stock",
        ),
        (
            kept,
            "keeps its stored reorder point, which does not follow the changed safety stock",
            "keep their stored reorder points, which do not follow the changed safety stock",
        ),
        (
            parts,
            "is used in whole units but has no order multiple, so a changed yield can start a part of a unit",
            "are used in whole units but have no order multiple, so a changed yield can start a part of a unit",
        ),
        (low, too_low, too_low),
    ];
    for (names, one, several) in texts {
        if !names.is_empty() {
            let (noun, text) = if names.len() == 1 {
                ("item", one)
            } else {
                ("items", several)
            };
            let text = text.replace("{early}", label("order_early_days"));
            warnings.push(format!("{} {noun} {text}: {}.", names.len(), list(names)));
        }
    }
    warnings.extend(known_sales(settings));
    warnings
}

/// Whether a policy changes this setting for a group.
fn changes<T: Copy>(setting: &ItemChanges<T>, group: ItemGroup) -> bool {
    setting
        .as_ref()
        .is_some_and(|setting| setting.get(group).is_some())
}

/// Warns that a comparison of both planning methods needs sales that become known later.
fn known_sales(settings: &RunSettings) -> Option<String> {
    let reorders = |policy: &Policy| policy.item_settings.planning_method.is_some();
    let policies = &settings.policies;
    let both = policies.iter().any(reorders) && !policies.iter().all(reorders);
    let mut conditions = settings.conditions.iter();
    let known = conditions.any(|condition| condition.sales_known_days.is_none());
    (both && known).then(|| {
        "A plan knows all sales from the start. This helps the policies that plan by need, so do \
         not compare them with a reorder point. Set Notice of sales in every condition."
            .to_owned()
    })
}

/// Lists at most ten names.
fn list(names: BTreeSet<String>) -> String {
    let count = names.len();
    let shown: Vec<_> = names.into_iter().take(SHOWN).collect();
    let mut text = shown.join(", ");
    if count > SHOWN {
        text += &format!(" and {} more", count - SHOWN);
    }
    text
}
