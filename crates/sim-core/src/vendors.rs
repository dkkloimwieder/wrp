//! Vendors: their prices and reliability, the choice between them and their results.
//!
//! The choice changes only the priorities in the planning inputs of a policy. The estimated
//! cost and all stock values keep the stored priorities.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{
    BomRevisionDef, ExtKey, ItemSource, NodeKey, PlanningSnapshot, SourceType, sources_for,
};
use rust_decimal::Decimal;

use crate::basis::{CostBasis, Period, minus, per, plus, round_value, times};
use crate::charts::{StockValues, VendorValues};
use crate::input::PlanningInputs;
use crate::result::round_stored;
use crate::settings::{ItemGroup, VendorChoice};
use crate::world::Purchase;
use crate::{SimError, error};

/// How often a vendor is late, and how many calendar days a late order has.
///
/// The days have a triangular distribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reliability {
    /// Percent of the orders that arrive on the promised date.
    pub on_time_pct: Decimal,
    /// Fewest days late of a late order.
    pub days_late_low: Decimal,
    /// The most common days late.
    pub days_late_likely: Decimal,
    /// Most days late.
    pub days_late_high: Decimal,
}

impl Reliability {
    /// Returns the mean days late over all orders, multiplied by 300.
    fn mean_days_late(&self) -> Decimal {
        let days = self.days_late_low + self.days_late_likely + self.days_late_high;
        (Decimal::ONE_HUNDRED - self.on_time_pct) * days
    }
}

/// Stored data of the vendors that every case shares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VendorData {
    /// Business number of each vendor, which decides its outages.
    pub numbers: BTreeMap<ExtKey, String>,
    /// Price of one base unit by purchase source, or the one of its item.
    pub prices: BTreeMap<ExtKey, Decimal>,
    /// Reliability of the purchase sources with own values.
    pub sources: BTreeMap<ExtKey, Reliability>,
    /// Reliability of the vendors with values.
    pub vendors: BTreeMap<ExtKey, Reliability>,
}

impl VendorData {
    /// Returns the values of a source, or those of its vendor. Absent means that nobody
    /// entered them.
    #[must_use]
    pub fn reliability(
        &self,
        source: Option<&ExtKey>,
        vendor: Option<&ExtKey>,
    ) -> Option<&Reliability> {
        let own = source.and_then(|id| self.sources.get(id));
        own.or_else(|| self.vendors.get(vendor?))
    }
}

/// Orders the purchase sources of each item and site by the choice of a policy.
///
/// Sources with equal values keep their stored order, and a source without a value comes last.
/// All other sources keep their place, also a purchase source that is not valid on any day of
/// the plans. If the order does not change, neither do the numbers.
pub fn choose(inputs: &mut PlanningInputs, choice: VendorChoice, vendors: &VendorData) {
    let value = |source: &ItemSource| match choice {
        VendorChoice::Stored => None,
        VendorChoice::Cheapest => vendors.prices.get(&source.id).copied(),
        VendorChoice::Fastest => Some(source.lead_time_days.into()),
        VendorChoice::MostReliable => vendors
            .reliability(Some(&source.id), source.vendor_id.as_ref())
            .map(Reliability::mean_days_late),
    };
    if choice == VendorChoice::Stored {
        return;
    }
    let snapshot = &mut inputs.snapshot;
    let (start, end) = (snapshot.snapshot_date, snapshot.calc_horizon_date);
    let is_offer = |source: &ItemSource| {
        source.source_type == SourceType::Buy
            && source.active
            && source.effective_date.is_none_or(|date| date <= end)
            && source.expiration_date.is_none_or(|date| start <= date)
    };
    let sources = &mut snapshot.sources;
    let mut places = BTreeMap::<_, Vec<usize>>::new();
    for (index, source) in sources.iter().enumerate() {
        places.entry(place(source)).or_default().push(index);
    }
    for rows in places.into_values() {
        let mut bought: Vec<_> = rows
            .iter()
            .filter(|index| is_offer(&sources[**index]))
            .map(|index| {
                let value = value(&sources[*index]);
                ((value.is_none(), value, sources[*index].priority), *index)
            })
            .collect();
        bought.sort_unstable();
        let mut slots: Vec<_> = bought.iter().map(|(key, _)| key.2).collect();
        slots.sort_unstable();
        // Each group of equal sources takes one stored priority. Its number inside this
        // priority separates it from the groups before it.
        let mut order: BTreeMap<_, _> = rows
            .iter()
            .map(|index| (*index, (sources[*index].priority, 0)))
            .collect();
        for (position, (key, index)) in bought.iter().enumerate() {
            let place = match position.checked_sub(1).map(|before| &bought[before]) {
                Some((equal, before)) if equal == key => order[before],
                Some((_, before)) if order[before].0 == slots[position] => {
                    (slots[position], order[before].1 + 1)
                }
                _ => (slots[position], 0),
            };
            order.insert(*index, place);
        }
        let numbers = ranks(rows.iter().map(|index| order[index]));
        if numbers != ranks(rows.iter().map(|index| sources[*index].priority)) {
            for (index, number) in rows.iter().zip(numbers) {
                sources[*index].priority = number;
            }
        }
    }
}

fn place(source: &ItemSource) -> NodeKey {
    NodeKey {
        item_id: source.item_id.clone(),
        site_location_id: source.site_location_id.clone(),
    }
}

/// Returns the place of each value among the different values, from one.
fn ranks<T: Ord>(values: impl Iterator<Item = T> + Clone) -> Vec<u32> {
    let known: BTreeSet<_> = values.clone().collect();
    let numbers: BTreeMap<_, _> = known.into_iter().zip(1..).collect();
    values.map(|value| numbers[&value]).collect()
}

/// Returns the source of each item and site that MRP prefers on the first day, among those
/// that fit.
pub(crate) fn first_sources(
    snapshot: &PlanningSnapshot,
    fits: impl Fn(&ItemSource) -> bool,
) -> BTreeMap<NodeKey, &ItemSource> {
    let mut places = BTreeMap::<_, Vec<_>>::new();
    for source in snapshot.sources.iter().filter(|source| fits(source)) {
        places.entry(place(source)).or_default().push(source);
    }
    let first = places.into_iter().filter_map(|(node, rows)| {
        let (_, valid) = sources_for(&rows, snapshot.snapshot_date, snapshot);
        let first = valid
            .into_iter()
            .min_by_key(|row| (row.priority, &row.id))?;
        Some((node, first))
    });
    first.collect()
}

/// Finds the vendors of an item and of everything below it.
struct Origins<'a> {
    sources: BTreeMap<NodeKey, &'a ItemSource>,
    boms: BTreeMap<&'a ExtKey, &'a BomRevisionDef>,
    known: BTreeMap<NodeKey, BTreeSet<&'a ExtKey>>,
}

impl<'a> Origins<'a> {
    /// The calculation of the costs refuses a cycle, so the search ends.
    fn vendors(&mut self, node: NodeKey) -> BTreeSet<&'a ExtKey> {
        if let Some(known) = self.known.get(&node) {
            return known.clone();
        }
        let mut found = BTreeSet::new();
        if let Some(source) = self.sources.get(&node).copied() {
            if source.source_type == SourceType::Buy {
                found.extend(&source.vendor_id);
            }
            if let Some(site) = &source.src_site_location_id {
                found.extend(self.vendors(NodeKey {
                    item_id: source.item_id.clone(),
                    site_location_id: site.clone(),
                }));
            }
            let revision = source.bom_revision_id.as_ref();
            let revision = revision.and_then(|id| self.boms.get(id)).copied();
            for line in revision.into_iter().flat_map(|bom| &bom.components) {
                found.extend(self.vendors(NodeKey {
                    item_id: line.component_item_id.clone(),
                    site_location_id: source.site_location_id.clone(),
                }));
            }
        }
        self.known.insert(node, found.clone());
        found
    }
}

/// Counts for each vendor the sold items that contain an item from it, at any level.
///
/// The source with the first priority of the policy decides.
pub(crate) fn sold_items(inputs: &PlanningInputs) -> BTreeMap<&ExtKey, u32> {
    let boms = inputs.snapshot.boms.iter();
    let mut origins = Origins {
        sources: first_sources(&inputs.snapshot, |_| true),
        boms: boms.map(|bom| (&bom.id, bom)).collect(),
        known: BTreeMap::new(),
    };
    let mut items = BTreeMap::<&ExtKey, BTreeSet<&ExtKey>>::new();
    for sale in &inputs.opening.sales {
        let item_id = &sale.node.item_id;
        let node = NodeKey {
            item_id: item_id.clone(),
            site_location_id: sale.node.site_location_id.clone(),
        };
        for vendor in origins.vendors(node) {
            items.entry(vendor).or_default().insert(item_id);
        }
    }
    let count = |items: BTreeSet<_>| u32::try_from(items.len()).unwrap_or(u32::MAX);
    let rows = items.into_iter();
    rows.map(|(vendor, items)| (vendor, count(items))).collect()
}

/// A purchase source with its price.
#[derive(Debug, Clone)]
struct Offer {
    vendor: Option<usize>,
    source: ItemSource,
    price: Decimal,
}

/// The vendors of a run and their offers.
#[derive(Debug, Clone)]
pub(crate) struct VendorBasis {
    vendors: Vec<ExtKey>,
    // One entry for each place of the cost basis.
    offers: Vec<Vec<Offer>>,
    // Vendor of the preferred source of each bought item.
    first: Vec<Option<usize>>,
}

impl VendorBasis {
    /// Collects the vendors of all purchase sources with a price.
    pub(crate) fn new<'a>(
        places: impl Iterator<Item = (&'a NodeKey, ItemGroup, &'a ExtKey)>,
        sources: impl Iterator<Item = (&'a ItemSource, Decimal)>,
    ) -> Self {
        let mut rows = BTreeMap::<_, Vec<_>>::new();
        let mut vendors = BTreeSet::new();
        for (source, price) in sources {
            vendors.extend(source.vendor_id.clone());
            rows.entry(place(source)).or_default().push((source, price));
        }
        let vendors: Vec<_> = vendors.into_iter().collect();
        let mut basis = Self {
            offers: Vec::new(),
            first: Vec::new(),
            vendors,
        };
        for (node, group, preferred) in places {
            let rows = rows.remove(node).unwrap_or_default().into_iter();
            let offers = rows.map(|(source, price)| Offer {
                vendor: basis.position(source.vendor_id.as_ref()),
                source: source.clone(),
                price,
            });
            let offers: Vec<_> = offers.collect();
            let first = offers.iter().find(|offer| offer.source.id == *preferred);
            let first = first.filter(|_| group == ItemGroup::Purchased);
            basis.first.push(first.and_then(|offer| offer.vendor));
            basis.offers.push(offers);
        }
        basis
    }

    /// Returns every vendor in the order of the results.
    pub(crate) fn vendors(&self) -> &[ExtKey] {
        &self.vendors
    }

    fn position(&self, vendor: Option<&ExtKey>) -> Option<usize> {
        self.vendors.binary_search(vendor?).ok()
    }

    /// Returns the lowest price of a source that is valid on a date.
    fn lowest(&self, place: usize, date: NaiveDate, paid: Decimal) -> Decimal {
        let valid = self.offers[place].iter();
        let valid = valid.filter(|offer| offer.source.valid_on(date));
        valid.map(|offer| offer.price).fold(paid, Decimal::min)
    }
}

/// The purchases of one trial by vendor.
///
/// A vendor without a source has no values.
#[derive(Debug)]
pub(crate) struct VendorBook<'a> {
    pub(crate) days: Option<crate::recording::PurchaseTrial>,
    basis: &'a CostBasis,
    first: Vec<Option<usize>>,
    values: Vec<VendorValues>,
    /// Units that the run ordered, by place and vendor.
    ordered: BTreeMap<(usize, usize), Decimal>,
}

impl<'a> VendorBook<'a> {
    pub(crate) fn new(basis: &'a CostBasis) -> Self {
        let vendors = basis.vendors();
        Self {
            basis,
            days: None,
            first: vendors.first.clone(),
            values: vec![VendorValues::default(); vendors.vendors.len()],
            ordered: BTreeMap::new(),
        }
    }

    /// Uses the priorities of a policy for the stock that nobody ordered.
    pub(crate) fn choose(&mut self, snapshot: &PlanningSnapshot) {
        let sources = first_sources(snapshot, |_| true);
        for (place, first) in self.basis.places().iter().zip(&mut self.first) {
            if first.is_some()
                && let Some(source) = sources.get(&place.node)
            {
                *first = self.basis.vendors().position(source.vendor_id.as_ref());
            }
        }
    }

    /// Counts a new order. `counted` is whether its day counts.
    pub(crate) fn placed(&mut self, purchase: &Purchase, counted: bool) -> Result<(), SimError> {
        let place = self.basis.position(&purchase.node)?;
        let vendor = self.basis.vendors().position(purchase.vendor_id.as_ref());
        if let Some(vendor) = vendor {
            let units = self.ordered.entry((place, vendor)).or_default();
            *units = plus(*units, purchase.quantity)?;
            self.values[vendor].orders += u32::from(counted);
            if counted && let Some(date) = purchase.issue_date {
                crate::recording::PurchaseTrial::change(&mut self.days, vendor, date, |d| {
                    d.values.orders += 1;
                    Some(())
                });
            }
        }
        Ok(())
    }

    /// Counts goods that arrive. `counted` is whether their day counts.
    pub(crate) fn received(
        &mut self,
        purchase: &Purchase,
        (price, value): (Decimal, Decimal),
        counted: bool,
    ) -> Result<(), SimError> {
        let place = self.basis.position(&purchase.node)?;
        let vendors = self.basis.vendors();
        let Some(vendor) = vendors.position(purchase.vendor_id.as_ref()) else {
            return Ok(());
        };
        let values = &mut self.values[vendor];
        delivery(
            values,
            &mut self.days,
            vendor,
            purchase,
            purchase.arrival_date,
            self.basis.period(),
        )?;
        if counted {
            let lowest = vendors.lowest(place, purchase.receipt_date, price);
            let more = times(purchase.quantity, minus(price, lowest)?)?;
            values.purchase_value = plus(values.purchase_value, value)?;
            values.price_difference = plus(values.price_difference, round_value(more))?;
            crate::recording::PurchaseTrial::change(
                &mut self.days,
                vendor,
                purchase.arrival_date,
                |d| {
                    d.values.purchase_value = d.values.purchase_value.checked_add(value)?;
                    d.values.price_difference =
                        d.values.price_difference.checked_add(round_value(more))?;
                    Some(())
                },
            );
        }
        Ok(())
    }

    /// Counts the deliveries that are missing at the end of the counted days.
    pub(crate) fn close<'p>(
        &mut self,
        purchases: impl Iterator<Item = &'p Purchase>,
    ) -> Result<(), SimError> {
        let period = self.basis.period();
        for purchase in purchases {
            let vendor = self.basis.vendors().position(purchase.vendor_id.as_ref());
            if let Some(vendor) = vendor {
                // The first day after the counted ones is the earliest possible arrival.
                let values = &mut self.values[vendor];
                delivery(
                    values,
                    &mut self.days,
                    vendor,
                    purchase,
                    period.end_date(),
                    period,
                )?;
            }
        }
        Ok(())
    }

    /// Adds the average stock value of the bought items.
    ///
    /// The vendors of an item share it by the units that the run ordered from each.
    pub(crate) fn finish(mut self, stock: &[StockValues]) -> Result<Vec<VendorValues>, SimError> {
        let places = self.basis.places();
        let days = stock.len() / places.len().max(1);
        for (index, place) in places.iter().enumerate() {
            let Some(first) = self.first[index] else {
                continue;
            };
            let mut area = stock[index * days..][..days].iter();
            let area = area.try_fold(Decimal::ZERO, |sum, day| plus(sum, day.unit_seconds))?;
            let average = per(area, self.basis.period().seconds().into())?;
            let value = times(average, place.standard)?;
            let ordered = self.ordered.range((index, 0)..(index + 1, 0));
            let mut shares: Vec<_> = ordered.map(|(key, units)| (key.1, *units)).collect();
            if shares.is_empty() {
                shares.push((first, Decimal::ONE));
            }
            let all = shares
                .iter()
                .try_fold(Decimal::ZERO, |sum, row| plus(sum, row.1))?;
            for (vendor, units) in shares {
                let values = &mut self.values[vendor];
                values.stock_value = plus(values.stock_value, per(times(value, units)?, all)?)?;
            }
        }
        for values in &mut self.values {
            values.purchase_value = round_stored(values.purchase_value);
            values.price_difference = round_stored(values.price_difference);
            values.stock_value = round_stored(values.stock_value);
        }
        Ok(self.values)
    }
}

/// Counts a purchase whose first receipt date is a counted day.
fn delivery(
    values: &mut VendorValues,
    days_by_vendor: &mut Option<crate::recording::PurchaseTrial>,
    vendor: usize,
    purchase: &Purchase,
    arrival: NaiveDate,
    period: Period,
) -> Result<(), SimError> {
    if period.contains_date(purchase.receipt_date) {
        let days = arrival
            .signed_duration_since(purchase.receipt_date)
            .num_days();
        let days = u32::try_from(days).unwrap_or(0);
        crate::recording::PurchaseTrial::change(
            days_by_vendor,
            vendor,
            purchase.receipt_date,
            |d| {
                d.values.deliveries += 1;
                d.values.on_time += u32::from(days == 0);
                d.values.late_days = d.values.late_days.checked_add(days)?;
                if days > 0 {
                    d.highest = d.highest.max(Some(i16::try_from(days).ok()?));
                }
                Some(())
            },
        );
        values.deliveries += 1;
        values.on_time += u32::from(days == 0);
        let sum = values.late_days.checked_add(days);
        values.late_days = sum.ok_or_else(|| error::arithmetic_overflow("days late"))?;
    }
    Ok(())
}
