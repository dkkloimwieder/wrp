//! Changes of the item settings in a policy.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::{Decimal, RoundingStrategy};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use super::{FaultCode, Faults};
use crate::registry::{self, Mode, Place};

/// A change of a stored value.
///
/// In JSON this is an object with exactly one of the keys `set` and `percent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Change<T> {
    /// One value in place of every stored value.
    Set(T),
    /// The stored value plus or minus this percent.
    Percent(Decimal),
}

impl Change<u32> {
    /// Returns the changed number of days, rounded half up and not below zero.
    #[must_use]
    pub fn days(self, stored: u32) -> u32 {
        match self {
            Self::Set(days) => days,
            Self::Percent(percent) => {
                let factor = (Decimal::ONE_HUNDRED + percent).max(Decimal::ZERO);
                let days = Decimal::from(stored).checked_mul(factor);
                let days = days.map(|days| days / Decimal::ONE_HUNDRED);
                let days = days.map(|days| {
                    days.round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero)
                });
                days.and_then(|days| u32::try_from(days).ok())
                    .unwrap_or(u32::MAX)
            }
        }
    }
}

/// One value for all items, or one value for each item group.
///
/// In JSON the groups are the keys of an object. A group that is absent keeps
/// its stored values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum ByGroup<T> {
    /// The same value for all items.
    All(T),
    /// An own value for some of the groups.
    Groups {
        /// Items that are bought.
        #[serde(skip_serializing_if = "Option::is_none")]
        purchased: Option<T>,
        /// Made items that are a part of another item.
        #[serde(skip_serializing_if = "Option::is_none")]
        assembly: Option<T>,
        /// Made items that are no part of another item.
        #[serde(skip_serializing_if = "Option::is_none")]
        finished: Option<T>,
    },
}

impl<T> ByGroup<T> {
    /// Returns the value for a group. Absent means the stored value.
    pub fn get(&self, group: ItemGroup) -> Option<&T> {
        match self {
            Self::All(value) => Some(value),
            Self::Groups {
                purchased,
                assembly,
                finished,
            } => match group {
                ItemGroup::Purchased => purchased.as_ref(),
                ItemGroup::Assembly => assembly.as_ref(),
                ItemGroup::Finished => finished.as_ref(),
            },
        }
    }
}

/// The group of an item in the stock values and in the item settings.
///
/// An item that arrives by transfer has the group of its origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemGroup {
    /// The item is bought.
    Purchased,
    /// The item is made and is a part of another item.
    Assembly,
    /// The item is made and is no part of another item.
    Finished,
}

impl ItemGroup {
    /// All groups in the order of the answers.
    pub const ALL: [Self; 3] = [Self::Purchased, Self::Assembly, Self::Finished];

    /// Returns the name of the group in JSON.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Purchased => "purchased",
            Self::Assembly => "assembly",
            Self::Finished => "finished",
        }
    }

    /// Returns the name for a user.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Purchased => "Purchased items",
            Self::Assembly => "Assemblies",
            Self::Finished => "Finished items",
        }
    }

    /// Returns the name inside a sentence.
    #[must_use]
    pub fn plural(self) -> &'static str {
        match self {
            Self::Purchased => "purchased items",
            Self::Assembly => "assemblies",
            Self::Finished => "finished items",
        }
    }
}

/// A planning method that a policy can set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanningChoice {
    /// Order from the stock level.
    Rop,
}

/// A change of one item setting for all items or for each group.
pub type ItemChanges<T> = Option<ByGroup<Change<T>>>;

/// Changes of the stored item settings that only the planner of a policy sees.
///
/// An absent setting keeps the stored value of each item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ItemSettings {
    /// Safety stock in units.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_stock_qty: ItemChanges<Decimal>,
    /// Safety stock in days of the average demand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_stock_days: ItemChanges<u32>,
    /// Days whose needs share one order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_period_days: ItemChanges<u32>,
    /// Quantity of each order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixed_order_qty: ItemChanges<Decimal>,
    /// Stock at which MRP orders again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reorder_point_qty: ItemChanges<Decimal>,
    /// Stock that an order fills up to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_stock_qty: ItemChanges<Decimal>,
    /// Working days that a purchase arrives before its need.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_early_days: ItemChanges<u32>,
    /// Good units that the plan expects from 100 started units.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planned_yield_pct: ItemChanges<Decimal>,
    /// Extra parts that the plan adds, in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrap_allowance_pct: ItemChanges<Decimal>,
    /// Method that MRP uses for purchased items.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planning_method: ItemChanges<PlanningChoice>,
    /// Forecast quantities.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forecast_qty: ItemChanges<Decimal>,
    /// Own changes of single items. They win over the changes of the groups.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ItemEntry>,
}

/// Most entries of [ItemSettings::items] in one policy.
pub const MAX_ITEM_ENTRIES: usize = 1_000;

/// Changes of one item at one site.
///
/// The fields are those of [ItemSettings]. An absent one follows the group of the item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(missing_docs, reason = "ItemSettings explains the same names")]
pub struct ItemEntry {
    /// Number of the item.
    pub item: String,
    /// Number of the site.
    pub site: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety_stock_qty: Option<Change<Decimal>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety_stock_days: Option<Change<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_period_days: Option<Change<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_order_qty: Option<Change<Decimal>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reorder_point_qty: Option<Change<Decimal>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_stock_qty: Option<Change<Decimal>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_early_days: Option<Change<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_yield_pct: Option<Change<Decimal>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrap_allowance_pct: Option<Change<Decimal>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planning_method: Option<Change<PlanningChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast_qty: Option<Change<Decimal>>,
}

impl ItemEntry {
    /// Returns the mode and the number of each present change.
    fn changes(&self) -> Vec<(&'static str, (Mode, Option<Decimal>))> {
        // A new field does not compile until it is here.
        let Self {
            item: _,
            site: _,
            safety_stock_qty,
            safety_stock_days,
            order_period_days,
            fixed_order_qty,
            reorder_point_qty,
            max_stock_qty,
            order_early_days,
            planned_yield_pct,
            scrap_allowance_pct,
            planning_method,
            forecast_qty,
        } = self;
        let rows = [
            ("safety_stock_qty", safety_stock_qty.as_ref().map(plain)),
            ("safety_stock_days", safety_stock_days.as_ref().map(plain)),
            ("order_period_days", order_period_days.as_ref().map(plain)),
            ("fixed_order_qty", fixed_order_qty.as_ref().map(plain)),
            ("reorder_point_qty", reorder_point_qty.as_ref().map(plain)),
            ("max_stock_qty", max_stock_qty.as_ref().map(plain)),
            ("order_early_days", order_early_days.as_ref().map(plain)),
            ("planned_yield_pct", planned_yield_pct.as_ref().map(plain)),
            (
                "scrap_allowance_pct",
                scrap_allowance_pct.as_ref().map(plain),
            ),
            ("planning_method", planning_method.as_ref().map(plain)),
            ("forecast_qty", forecast_qty.as_ref().map(plain)),
        ];
        let rows = rows.into_iter();
        rows.filter_map(|(key, change)| Some((key, change?)))
            .collect()
    }
}

/// One change without its type: its group, its mode and its number.
struct Entry {
    group: Option<ItemGroup>,
    mode: Mode,
    /// Absent for a choice.
    number: Option<Decimal>,
}

impl ItemSettings {
    /// Returns whether every item keeps its stored settings.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Returns the keys of the settings that a group or an item has, in the order of the list.
    #[must_use]
    pub fn keys(&self) -> Vec<&'static str> {
        let own = self.items.iter().flat_map(ItemEntry::changes);
        let groups = self.entries().into_iter().map(|(key, _)| key);
        let used: BTreeSet<_> = groups.chain(own.map(|(key, _)| key)).collect();
        let all = registry::SETTINGS.iter().map(|setting| setting.key);
        all.filter(|key| used.contains(key)).collect()
    }

    /// Returns the groups of each change that is present, or nothing for one change for all items.
    pub(crate) fn groups(&self) -> Vec<(&'static str, Option<Vec<ItemGroup>>)> {
        let entries = self.entries().into_iter();
        let groups = entries.map(|(key, entries)| {
            let groups = entries.into_iter().map(|entry| entry.group);
            (key, groups.collect())
        });
        groups.collect()
    }

    // A new field does not compile until it is here.
    fn entries(&self) -> Vec<(&'static str, Vec<Entry>)> {
        let Self {
            safety_stock_qty,
            safety_stock_days,
            order_period_days,
            fixed_order_qty,
            reorder_point_qty,
            max_stock_qty,
            order_early_days,
            planned_yield_pct,
            scrap_allowance_pct,
            planning_method,
            forecast_qty,
            items: _,
        } = self;
        let rows = [
            ("safety_stock_qty", entries(safety_stock_qty)),
            ("safety_stock_days", entries(safety_stock_days)),
            ("order_period_days", entries(order_period_days)),
            ("fixed_order_qty", entries(fixed_order_qty)),
            ("reorder_point_qty", entries(reorder_point_qty)),
            ("max_stock_qty", entries(max_stock_qty)),
            ("order_early_days", entries(order_early_days)),
            ("planned_yield_pct", entries(planned_yield_pct)),
            ("scrap_allowance_pct", entries(scrap_allowance_pct)),
            ("planning_method", entries(planning_method)),
            ("forecast_qty", entries(forecast_qty)),
        ];
        let rows = rows.into_iter();
        rows.filter_map(|(key, entries)| Some((key, entries?)))
            .collect()
    }

    /// Checks every change alone and the two forms of the safety stock together.
    pub(super) fn validate(&self, path: &str, faults: &mut Faults) {
        for (key, entries) in self.entries() {
            let place = format!("{path}.{key}");
            faults.check(!entries.is_empty(), &place, "must have a change");
            for entry in entries {
                check_change(
                    Place::ItemSettings,
                    key,
                    &place,
                    entry.group,
                    (entry.mode, entry.number),
                    faults,
                );
            }
        }
        self.check_safety_stock(path, faults);
        self.check_items(&format!("{path}.items"), faults);
    }

    fn check_items(&self, path: &str, faults: &mut Faults) {
        faults.check(
            self.items.len() <= MAX_ITEM_ENTRIES,
            path,
            format!("must have at most {MAX_ITEM_ENTRIES} entries"),
        );
        let mut places = BTreeMap::new();
        for (index, entry) in self.items.iter().enumerate() {
            let path = format!("{path}[{index}]");
            let changes = entry.changes();
            faults.check(!changes.is_empty(), &path, "must have a change");
            for (key, change) in changes {
                let place = format!("{path}.{key}");
                check_change(Place::ItemSettings, key, &place, None, change, faults);
            }
            if entry.safety_stock_qty.is_some() && entry.safety_stock_days.is_some() {
                let label = registry::setting(Place::ItemSettings, "safety_stock_qty")
                    .map_or("safety_stock_qty", |setting| setting.label);
                faults.add(
                    FaultCode::ConflictingSettings,
                    format!("{path}.safety_stock_days"),
                    format!("cannot be used together with {label}"),
                );
            }
            let first = *places.entry((&entry.item, &entry.site)).or_insert(index);
            faults.check(
                first == index,
                path,
                format!("is equal to the item and the site of entry {}", first + 1),
            );
        }
    }

    fn check_safety_stock(&self, path: &str, faults: &mut Faults) {
        let (Some(quantity), Some(days)) = (&self.safety_stock_qty, &self.safety_stock_days) else {
            return;
        };
        let both = ItemGroup::ALL.into_iter();
        let both = both.filter(|g| quantity.get(*g).is_some() && days.get(*g).is_some());
        let both: Vec<_> = both.collect();
        let label = registry::setting(Place::ItemSettings, "safety_stock_qty")
            .map_or("safety_stock_qty", |setting| setting.label);
        let mut conflict = |field: String, groups: &str| {
            faults.add(
                FaultCode::ConflictingSettings,
                field,
                format!("cannot be used together with {label} for {groups}"),
            );
        };
        let field = format!("{path}.safety_stock_days");
        if matches!(days, ByGroup::All(_)) {
            let names: Vec<_> = both.iter().map(|group| group.plural()).collect();
            if !names.is_empty() {
                conflict(field, &names.join(" and "));
            }
        } else {
            for group in both {
                conflict(format!("{field}.{}", group.key()), group.plural());
            }
        }
    }
}

/// Checks the mode, the group and the number of one change.
pub(super) fn check_change(
    place: Place,
    key: &str,
    path: &str,
    group: Option<ItemGroup>,
    (mode, number): (Mode, Option<Decimal>),
    faults: &mut Faults,
) {
    let setting = registry::setting(place, key);
    let Some(setting) = setting else {
        unreachable!("the setting {key} is missing in the registry")
    };
    let mut path = path.to_owned();
    if let Some(group) = group {
        path = format!("{path}.{}", group.key());
        if let Some(message) = setting.group_fault(group) {
            faults.add(FaultCode::UnsupportedMode, path, message);
            return;
        }
    }
    let path = format!("{path}.{}", mode.key());
    if let Some(message) = setting.mode_fault(mode) {
        faults.add(FaultCode::UnsupportedMode, path, message);
    } else if let Some(message) = number.and_then(|number| setting.number_fault(mode, number)) {
        faults.add(FaultCode::InvalidSetting, path, message);
    }
}

/// Returns the mode and the number of a change.
pub(super) fn plain<T: SetValue>(change: &Change<T>) -> (Mode, Option<Decimal>) {
    match change {
        Change::Set(value) => (Mode::Set, value.number()),
        Change::Percent(percent) => (Mode::Percent, Some(*percent)),
    }
}

fn entries<T: SetValue>(changes: &ItemChanges<T>) -> Option<Vec<Entry>> {
    let entry = |group, change: &Change<T>| {
        let (mode, number) = plain(change);
        Entry {
            group,
            mode,
            number,
        }
    };
    Some(match changes.as_ref()? {
        ByGroup::All(change) => vec![entry(None, change)],
        groups @ ByGroup::Groups { .. } => {
            let all = ItemGroup::ALL.into_iter();
            all.filter_map(|group| Some(entry(Some(group), groups.get(group)?)))
                .collect()
        }
    })
}

/// A value that `set` can have, with its form in JSON.
pub(super) trait SetValue: Copy {
    type Json: Serialize + DeserializeOwned;

    fn json(self) -> Self::Json;
    fn read(json: Self::Json) -> Self;
    /// Returns the number for the rules, or nothing for a choice.
    fn number(self) -> Option<Decimal>;
}

/// A decimal is text, because JSON readers round a number.
#[derive(Serialize, Deserialize)]
pub(super) struct DecimalText(#[serde(with = "rust_decimal::serde::str")] Decimal);

impl SetValue for Decimal {
    type Json = DecimalText;

    fn json(self) -> DecimalText {
        DecimalText(self)
    }

    fn read(json: DecimalText) -> Self {
        json.0
    }

    fn number(self) -> Option<Decimal> {
        Some(self)
    }
}

impl SetValue for u32 {
    type Json = Self;

    fn json(self) -> Self {
        self
    }

    fn read(json: Self) -> Self {
        json
    }

    fn number(self) -> Option<Decimal> {
        Some(self.into())
    }
}

impl SetValue for PlanningChoice {
    type Json = Self;

    fn json(self) -> Self {
        self
    }

    fn read(json: Self) -> Self {
        json
    }

    fn number(self) -> Option<Decimal> {
        None
    }
}

const ONE_MODE: &str = "a change must have exactly one of set and percent";

fn read_change<T: SetValue>(
    set: Option<T::Json>,
    percent: Option<DecimalText>,
) -> Result<Change<T>, &'static str> {
    match (set, percent) {
        (Some(value), None) => Ok(Change::Set(T::read(value))),
        (None, Some(percent)) => Ok(Change::Percent(percent.0)),
        _ => Err(ONE_MODE),
    }
}

impl<T: SetValue> Serialize for Change<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "snake_case")]
        enum Json<J> {
            Set(J),
            Percent(DecimalText),
        }
        match self {
            Self::Set(value) => Json::Set(value.json()),
            Self::Percent(percent) => Json::Percent(DecimalText(*percent)),
        }
        .serialize(serializer)
    }
}

impl<'de, T: SetValue> Deserialize<'de> for Change<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Json<J> {
            set: Option<J>,
            percent: Option<DecimalText>,
        }
        let json = Json::<T::Json>::deserialize(deserializer)?;
        read_change(json.set, json.percent).map_err(de::Error::custom)
    }
}

impl<'de, T: SetValue> Deserialize<'de> for ByGroup<Change<T>> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Json<J, C> {
            set: Option<J>,
            percent: Option<DecimalText>,
            purchased: Option<C>,
            assembly: Option<C>,
            finished: Option<C>,
        }
        let Json {
            set,
            percent,
            purchased,
            assembly,
            finished,
        } = Json::<T::Json, Change<T>>::deserialize(deserializer)?;
        let grouped = purchased.is_some() || assembly.is_some() || finished.is_some();
        match (set.is_some() || percent.is_some(), grouped) {
            (true, true) => Err(de::Error::custom(
                "one change for all items and a change for a group cannot be used together",
            )),
            (false, true) => Ok(Self::Groups {
                purchased,
                assembly,
                finished,
            }),
            (_, false) => read_change(set, percent)
                .map(Self::All)
                .map_err(de::Error::custom),
        }
    }
}
