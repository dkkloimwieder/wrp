//! Which planned orders become real at a plan.
//!
//! An order inside the window becomes real, and with it all other lots of its group. The
//! next plan would otherwise begin the group at another need and move the lots that are
//! left. Every order keeps its own planned dates.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Days, NaiveDate};
use mrp_core::{NodeKey, OrderType, PlannedOrderId, PlanningSnapshot, PoolNodeKey};

use crate::assign::PlannedLot;
use crate::settings::Policy;

/// The release windows of one policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRule {
    replan_days: u32,
    // Only the items with a planning time fence.
    fences: BTreeMap<NodeKey, u32>,
}

/// Planned purchases and transfers that become real until the next plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Releases {
    /// Transfers in the order of their numbers. They are real at the plan.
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
            replan_days: policy.replan_days,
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
    fn contains(&self, today: NaiveDate, lot: &PlannedLot) -> bool {
        let days = self.replan_days.saturating_add(self.fence(&lot.node));
        lot.release_date < after(today, days)
    }

    /// Finds the orders that become real between the plan of today and the next one.
    pub(crate) fn releases(
        &self,
        today: NaiveDate,
        lots: &BTreeMap<PlannedOrderId, PlannedLot>,
    ) -> Releases {
        let bought = |lot: &&PlannedLot| lot.order_type != OrderType::Work;
        let in_window = lots.values().filter(bought);
        let in_window = in_window.filter(|lot| self.contains(today, lot));
        let mut groups = BTreeSet::new();
        let mut alone = BTreeSet::new();
        for lot in in_window {
            match lot.group {
                Some(group) => groups.insert(group),
                None => alone.insert(lot.id),
            };
        }
        let chosen = |lot: &&PlannedLot| match lot.group {
            Some(group) => groups.contains(&group),
            None => alone.contains(&lot.id),
        };

        let mut transfers = Vec::new();
        let mut purchases = Vec::new();
        let mut first = BTreeMap::new();
        for lot in lots.values().filter(bought).filter(chosen) {
            if lot.order_type == OrderType::Transfer {
                transfers.push((lot.release_date, lot.id));
                continue;
            }
            purchases.push(lot);
            if let Some(group) = lot.group {
                let date = first.entry(group).or_insert(lot.release_date);
                *date = lot.release_date.min(*date);
            }
        }
        transfers.sort_unstable();
        let next_plan = after(today, self.replan_days);
        let purchases = purchases.into_iter().map(|lot| {
            // The group goes out together on its first release date.
            let date = lot.group.map_or(lot.release_date, |group| first[&group]);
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
