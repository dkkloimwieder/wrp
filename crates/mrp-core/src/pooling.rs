//! Shared grouping window of the items that can only be made.

use std::collections::BTreeMap;

use crate::{ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, SourceType};

/// Items and sites whose active sources are all make sources.
///
/// Source dates do not matter, so the answer is the same on every planning day.
#[derive(Debug, Clone, Default)]
pub struct OnlyMade<'a>(BTreeMap<(&'a ExtKey, &'a ExtKey), bool>);

impl<'a> OnlyMade<'a> {
    /// Collects the items from all sources, also from those outside the horizon.
    pub fn new(sources: &'a [ItemSource]) -> Self {
        let mut only_made = BTreeMap::new();
        // Inactive sources are present for their firm planned orders.
        for source in sources.iter().filter(|s| s.active) {
            *only_made
                .entry((&source.item_id, &source.site_location_id))
                .or_insert(true) &= source.source_type == SourceType::Make;
        }
        Self(only_made)
    }

    /// Whether the grouping window of a run replaces the period of this item.
    pub fn replaces_period(&self, policy: &ItemPlanningPolicy) -> bool {
        policy.mrp_enabled()
            && !policy.phantom
            && matches!(
                policy.lot_sizing_rule,
                LotSizingRule::L4l | LotSizingRule::Poq
            )
            && self.0.get(&(&policy.item_id, &policy.site_location_id)) == Some(&true)
    }
}

/// Plans each item that can only be made lot for lot with one grouping window.
pub fn pool_made_items(policies: &mut [ItemPlanningPolicy], sources: &[ItemSource], days: u32) {
    let only_made = OnlyMade::new(sources);
    for policy in policies {
        if only_made.replaces_period(policy) {
            policy.lot_sizing_rule = LotSizingRule::L4l;
            policy.period_order_days = None;
            policy.combine_days = days;
        }
    }
}
