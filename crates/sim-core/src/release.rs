//! Which work becomes real at a schedule and which other orders leave at a plan.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Days, NaiveDate};
use mrp_core::{NodeKey, OrderType, PlannedOrderId, PlanningSnapshot, PoolNodeKey};

use crate::assign::PlannedLot;
use crate::settings::{Policy, ReleasedWorkDates};

/// The release windows of one policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRule {
    pub(crate) keep_bookings: bool,
    replan_days: u32,
    release_days: u32,
    // Only the items with a planning time fence.
    fences: BTreeMap<NodeKey, u32>,
}

/// Planned orders that become real until the next plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Releases {
    /// Transfers in the order of their planned departures. They are real at the plan.
    pub(crate) transfers: Vec<PlannedOrderId>,
    /// Purchases with the date on which they go out.
    pub(crate) purchases: Vec<(NaiveDate, PlannedOrderId)>,
}

fn after(date: NaiveDate, days: u32) -> NaiveDate {
    date.checked_add_days(Days::new(days.into()))
        .unwrap_or(NaiveDate::MAX)
}

impl ReleaseRule {
    /// Reads the windows from a policy and the planning time fences of its items.
    pub fn new(policy: &Policy, snapshot: &PlanningSnapshot) -> Self {
        let fences = snapshot.policies.iter();
        let fences = fences
            .filter(|row| row.planning_time_fence_days > 0)
            .map(|row| {
                let node = NodeKey {
                    item_id: row.item_id.clone(),
                    site_location_id: row.site_location_id.clone(),
                };
                (node, row.planning_time_fence_days)
            });
        Self {
            keep_bookings: policy.effective_released_work_dates() == ReleasedWorkDates::Planned,
            replan_days: policy.replan_days,
            release_days: policy.effective_release_days(),
            fences: fences.collect(),
        }
    }

    fn fence(&self, node: &PoolNodeKey) -> u32 {
        if self.fences.is_empty() {
            return 0;
        }
        let key = NodeKey {
            item_id: node.item_id.clone(),
            site_location_id: node.site_location_id.clone(),
        };
        self.fences.get(&key).copied().unwrap_or(0)
    }

    // The first possible release of a new order is the date of the plan plus the fence.
    // So an order becomes real before the fence can move it.
    fn contains(&self, today: NaiveDate, lot: &PlannedLot, start: NaiveDate) -> bool {
        let mut days = self.replan_days.saturating_add(self.fence(&lot.node));
        if lot.order_type == OrderType::Work {
            days = days.max(self.release_days);
        }
        start < after(today, days)
    }

    pub(crate) fn release_job(&self, today: NaiveDate, lot: &PlannedLot, start: NaiveDate) -> bool {
        self.release_days > 0 && self.contains(today, lot, start)
    }

    // Without a release ahead, a work order becomes a job at its start.
    pub(crate) fn applies(&self, lot: &PlannedLot) -> bool {
        self.release_days > 0 || lot.order_type != OrderType::Work
    }

    pub(crate) fn starts_before_next_plan(&self, today: NaiveDate, lot: &PlannedLot) -> bool {
        lot.order_type == OrderType::Work && lot.mrp_dates.start < after(today, self.replan_days)
    }

    /// Finds the orders that become real between the plan of today and the next one.
    pub(crate) fn releases(
        &self,
        today: NaiveDate,
        lots: &BTreeMap<PlannedOrderId, PlannedLot>,
    ) -> Releases {
        let ready = || {
            lots.values()
                .filter(|lot| lot.order_type != OrderType::Work)
        };
        let groups: BTreeSet<_> = ready()
            .filter(|lot| self.contains(today, lot, lot.release_date))
            .map(|lot| lot.group)
            .collect();
        let chosen = ready().filter(|lot| groups.contains(&lot.group));
        let mut transfers = Vec::new();
        let mut purchases = Vec::new();
        let mut first = BTreeMap::new();
        for lot in chosen {
            match lot.order_type {
                OrderType::Work => unreachable!("only transfers and purchases remain"),
                OrderType::Transfer => transfers.push((lot.release_date, lot.id)),
                OrderType::Purchase => {
                    purchases.push(lot);
                    let date = first.entry(lot.group).or_insert(lot.release_date);
                    *date = lot.release_date.min(*date);
                }
            }
        }
        // The map already gives planned lot order. Preserve it in real IDs.
        let next_plan = after(today, self.replan_days);
        let purchases = purchases.into_iter().map(|lot| {
            // The group goes out together on its first release date.
            let date = first[&lot.group];
            // The next plan could still change a later purchase.
            let date = if date < next_plan { date } else { today };
            (date.max(today), lot.id)
        });
        Releases {
            transfers: transfers.into_iter().map(|(_, id)| id).collect(),
            purchases: purchases.collect(),
        }
    }
}
