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
    #[cfg(feature = "test-util")]
    pub(crate) first_only: bool,
    dated: bool,
    replan_days: u32,
    release_days: u32,
    // Only the items with a planning time fence.
    fences: BTreeMap<NodeKey, u32>,
}

/// Planned orders that become real until the next plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Releases {
    /// Work orders in the order of their due times. They are real at the plan.
    pub(crate) jobs: Vec<PlannedOrderId>,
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
            #[cfg(feature = "test-util")]
            first_only: false,
            dated: snapshot.netting != mrp_core::Netting::Present,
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
    fn contains(&self, today: NaiveDate, lot: &PlannedLot) -> bool {
        let mut days = self.replan_days.saturating_add(self.fence(&lot.node));
        if lot.order_type == OrderType::Work {
            days = days.max(self.release_days);
        }
        lot.release_date < after(today, days)
    }

    // Without a release ahead, a work order becomes a job at its start.
    pub(crate) fn applies(&self, lot: &PlannedLot) -> bool {
        self.release_days > 0 || lot.order_type != OrderType::Work
    }

    /// Whether a work order starts before the next plan and is not real before its start.
    ///
    /// The scheduler gives a lot no place before all its parts come. So the factory asks at
    /// the plan if the lot can run with fewer units.
    pub(crate) fn starts_before_next_plan(&self, today: NaiveDate, lot: &PlannedLot) -> bool {
        !self.applies(lot) && lot.release_date < after(today, self.replan_days)
    }

    /// Finds the orders that become real between the plan of today and the next one.
    pub(crate) fn releases(
        &self,
        today: NaiveDate,
        lots: &BTreeMap<PlannedOrderId, PlannedLot>,
    ) -> Releases {
        let ready = || lots.values().filter(|lot| self.applies(lot));
        let mut groups = BTreeSet::new();
        let mut alone = BTreeSet::new();
        for lot in ready().filter(|lot| self.contains(today, lot)) {
            match lot.group {
                Some(group) => groups.insert(group),
                None => alone.insert(lot.id),
            };
        }
        let chosen = ready().filter(|lot| match lot.group {
            Some(group) => groups.contains(&group),
            None => alone.contains(&lot.id),
        });

        let mut jobs = Vec::new();
        let mut transfers = Vec::new();
        let mut purchases = Vec::new();
        let mut first = BTreeMap::new();
        #[cfg(feature = "test-util")]
        let mut seen = BTreeSet::new();
        for lot in chosen {
            #[cfg(feature = "test-util")]
            if self.first_only && lot.group.is_some_and(|group| !seen.insert(group)) {
                continue;
            }
            match lot.order_type {
                OrderType::Work => jobs.push((lot.due_at, lot.id)),
                OrderType::Transfer => transfers.push((lot.release_date, lot.id)),
                OrderType::Purchase => {
                    purchases.push(lot);
                    if let Some(group) = lot.group {
                        let date = first.entry(group).or_insert(lot.release_date);
                        *date = lot.release_date.min(*date);
                    }
                }
            }
        }
        // The map already gives planned lot order. Preserve it in real IDs.
        if !self.dated {
            jobs.sort_unstable();
            transfers.sort_unstable();
        }
        let next_plan = after(today, self.replan_days);
        let purchases = purchases.into_iter().map(|lot| {
            // The group goes out together on its first release date.
            let date = lot.group.map_or(lot.release_date, |group| first[&group]);
            // The next plan could still change a later purchase.
            let date = if date < next_plan { date } else { today };
            (date.max(today), lot.id)
        });
        Releases {
            jobs: jobs.into_iter().map(|(_, id)| id).collect(),
            transfers: transfers.into_iter().map(|(_, id)| id).collect(),
            purchases: purchases.collect(),
        }
    }
}
