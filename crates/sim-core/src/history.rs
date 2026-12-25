//! What the factory remembers of the plans that made its orders.
//!
//! After the release of a lot, its needs have other dates and its goods can come early. MRP
//! would then form other groups and lots. So the factory keeps some values of the plan for
//! each real order, also after the order is closed. MRP gets them as [mrp_core::PlanHistory]
//! and sees its earlier plan again.
//!
//! Nothing here changes what the factory does. Each value has an end, and
//! [History::forget] removes it on this date.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{ExtKey, LotGroup, LotOrigin, PoolNodeKey};
use rust_decimal::Decimal;

use crate::SimError;
use crate::ids::{JobId, SupplyKey};
use crate::stock::add;

/// Values of a planned lot that count after the lot became a real order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LotMemory {
    /// Values that MRP gave to the lot.
    pub origin: LotOrigin,
    /// First date on which good units in stock do not count as early any more.
    ///
    /// This is the plan date of the lot. The units of a safety stock refill count longer,
    /// for the days that the refill covers.
    pub units_end: NaiveDate,
    /// First date after the group of the lot.
    pub group_end: NaiveDate,
}

/// Hours that MRP booked for one operation of a lot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookedOperation {
    /// Work center that does the work.
    pub work_center_id: ExtKey,
    /// Seconds of each day. Empty only for a late lot, which books no hours.
    pub days: BTreeMap<NaiveDate, i64>,
}

/// Units of one part that an order took out of the stock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakenPart {
    /// Item, site and pool of the part.
    pub node: Arc<PoolNodeKey>,
    /// BOM line keys from the order to the part, one for each level. Empty for a transfer.
    pub path: Vec<Arc<str>>,
    /// Units taken.
    pub quantity: Decimal,
}

/// A real order with the values of its lot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastLot {
    /// Item, site and pool that get the goods.
    pub node: Arc<PoolNodeKey>,
    /// Values of the plan that made the order.
    pub memory: LotMemory,
    /// Planned release with the hours of other work, which never changes.
    pub release_date: NaiveDate,
    /// Good units that became usable.
    pub units: Decimal,
    /// Parts that the order took.
    pub parts: Vec<TakenPart>,
}

/// Everything that the factory remembers for the next plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    orders: BTreeMap<SupplyKey, PastLot>,
    // The first date after each group.
    groups: BTreeMap<(Arc<PoolNodeKey>, LotGroup), NaiveDate>,
    hours: BTreeMap<JobId, Vec<BookedOperation>>,
}

impl History {
    /// Returns the open orders and the closed ones whose values still count, in key order.
    pub fn orders(&self) -> &BTreeMap<SupplyKey, PastLot> {
        &self.orders
    }

    /// Iterates over the groups that have real orders and have not ended.
    pub fn groups(&self) -> impl ExactSizeIterator<Item = (&PoolNodeKey, LotGroup)> {
        self.groups.keys().map(|(node, group)| (&**node, *group))
    }

    /// Returns the hours of the finished jobs whose booked days are not over.
    pub fn hours(&self) -> &BTreeMap<JobId, Vec<BookedOperation>> {
        &self.hours
    }

    /// Remembers a lot that becomes real.
    pub(crate) fn begin(
        &mut self,
        order: SupplyKey,
        node: &Arc<PoolNodeKey>,
        release_date: NaiveDate,
        memory: LotMemory,
    ) {
        let group = (node.clone(), memory.origin.group);
        self.groups.insert(group, memory.group_end);
        let lot = PastLot {
            node: node.clone(),
            memory,
            release_date,
            units: Decimal::ZERO,
            parts: Vec::new(),
        };
        self.orders.insert(order, lot);
    }

    /// Counts good units that are usable now.
    pub(crate) fn add_units(
        &mut self,
        order: SupplyKey,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        if let Some(lot) = self.orders.get_mut(&order) {
            lot.units = add(lot.units, quantity)?;
        }
        Ok(())
    }

    /// Remembers a part that an order took.
    pub(crate) fn add_part(&mut self, order: SupplyKey, part: TakenPart) {
        if let Some(lot) = self.orders.get_mut(&order) {
            lot.parts.push(part);
        }
    }

    /// Keeps the hours of a finished job. Its days stay booked until they are over.
    pub(crate) fn keep_hours(&mut self, job: JobId, booked: Vec<BookedOperation>) {
        self.hours.insert(job, booked);
    }

    /// Removes every value that ended before this date.
    pub(crate) fn forget(&mut self, today: NaiveDate, is_open: impl Fn(SupplyKey) -> bool) {
        self.orders.retain(|order, lot| {
            let LotMemory {
                origin, units_end, ..
            } = &lot.memory;
            today < origin.plan_date
                || today < origin.plan_release
                || today < *units_end
                || is_open(*order)
        });
        self.groups.retain(|_, end| today < *end);
        self.hours.retain(|_, booked| {
            let mut last = booked.iter().filter_map(|row| row.days.last_key_value());
            last.any(|(day, _)| *day >= today)
        });
    }
}
