//! What the generators need to know about the items, their parts and the work centers.

use std::collections::{BTreeMap, BTreeSet};

use cost_core::{Names, StandardCosts};
use mrp_core::lot_sizing::{self, StartQty};
use mrp_core::{ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, NodeKey, PlanningSnapshot};
use rust_decimal::Decimal;
use sim_core::SimError;
use sim_core::demand::NeedPaths;
use sim_core::item_settings::ItemContext;

/// A work center with its open time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkCenter {
    /// Key of the work center.
    pub id: ExtKey,
    /// Business number.
    pub number: String,
    /// Descriptive name.
    pub name: String,
    /// Number of the site.
    pub site: String,
    /// Open seconds of all its active stations in a normal week.
    pub week_s: u64,
}

/// One operation of a made item.
#[derive(Debug, Clone)]
pub(super) struct Step {
    /// Position in [Factory::centers].
    pub(super) center: usize,
    /// Setup seconds of each lot.
    pub(super) setup_s: Decimal,
    /// Started units of one hour.
    pub(super) run_rate: Decimal,
    pub(super) input_rate: Decimal,
}

/// An item at a site with the rules for its orders.
#[derive(Debug, Clone)]
pub(super) struct Good {
    /// Number of the item.
    pub(super) item: String,
    /// Number of the site.
    pub(super) site: String,
    /// Days of the needs that share one order, at least 1.
    pub(super) period_days: u32,
    /// Units started of the smallest lot. Zero means no limit.
    pub(super) smallest: Decimal,
    /// Units started of the largest lot.
    pub(super) largest: Option<Decimal>,
    /// Operations in their order. Empty for a purchase and a transfer.
    pub(super) steps: Vec<Step>,
}

/// The stored items, their preferred sources and the work centers.
///
/// Nothing here depends on a policy or a condition of a run. So all cases get the same
/// orders and the same stock.
#[derive(Debug, Clone)]
pub struct Factory {
    pub(super) paths: NeedPaths,
    /// One entry for each node of the paths.
    pub(super) goods: Vec<Good>,
    pub(super) centers: Vec<WorkCenter>,
    /// The source that sets the standard cost.
    pub(super) preferred: BTreeMap<NodeKey, ExtKey>,
    /// Items that a BOM uses in parts of a unit.
    fractional: BTreeSet<ExtKey>,
    /// Items whose unit type has whole units.
    whole: BTreeSet<ExtKey>,
}

/// Largest and smallest lot of a source in units started.
fn lot_limits(
    source: &ItemSource,
    policy: Option<&ItemPlanningPolicy>,
) -> Result<(Decimal, Option<Decimal>), SimError> {
    let bounds = lot_sizing::validate(source)?;
    let fixed = policy.filter(|row| row.lot_sizing_rule == LotSizingRule::Foq);
    let Some(fixed) = fixed.and_then(|row| row.fixed_order_qty) else {
        return Ok((bounds.lower(), bounds.upper()));
    };
    // Each order of a fixed quantity is one batch, after the multiple and the minimum.
    let batch = bounds.split_total(StartQty::new(fixed))?.start;
    let lot = bounds.upper().map_or(batch, |upper| batch.min(upper));
    Ok((lot, Some(lot)))
}

/// Returns the days whose needs share one order.
///
/// The setting that combines days for the complete system does not count, because a copy of
/// a run would change with it.
fn period_days(policy: Option<&ItemPlanningPolicy>) -> u32 {
    let days = policy.map(|row| match row.lot_sizing_rule {
        LotSizingRule::Poq => row.period_order_days.unwrap_or(1),
        LotSizingRule::L4l => row.combine_days,
        LotSizingRule::Foq | LotSizingRule::MinMax => 1,
    });
    days.unwrap_or(1).max(1)
}

impl Factory {
    /// Collects the facts from the stored data.
    ///
    /// Give the snapshot and the answer of [cost_core::standard_costs] for the same days, and
    /// all work centers.
    ///
    /// # Errors
    ///
    /// Returns the errors of the sourcing graph, and lot limits that MRP refuses.
    ///
    /// # Panics
    ///
    /// Panics if a used operation has a work center that is not in the list.
    pub fn new(
        snapshot: &PlanningSnapshot,
        costs: &StandardCosts,
        names: &Names,
        mut centers: Vec<WorkCenter>,
    ) -> Result<Self, SimError> {
        let context = ItemContext::new(snapshot, costs)?;
        let paths = NeedPaths::new(snapshot, &context);
        let sources: BTreeMap<_, _> = snapshot.sources.iter().map(|row| (&row.id, row)).collect();
        let policies = snapshot.policies.iter();
        let policies: BTreeMap<_, _> = policies
            .map(|row| ((&row.item_id, &row.site_location_id), row))
            .collect();
        centers.sort_by(|a, b| a.id.cmp(&b.id));
        let positions = centers.iter().enumerate();
        let positions: BTreeMap<_, _> = positions.map(|(at, row)| (&row.id, at)).collect();
        let name = |names: &BTreeMap<ExtKey, cost_core::Name>, id: &ExtKey| {
            names
                .get(id)
                .map_or_else(|| id.0.clone(), |name| name.number.clone())
        };
        let mut goods = Vec::with_capacity(paths.nodes().len());
        for node in paths.nodes() {
            let policy = policies
                .get(&(&node.item_id, &node.site_location_id))
                .copied();
            let source = costs.preferred.get(node);
            let (mut smallest, mut largest, mut steps) = (Decimal::ZERO, None, Vec::new());
            if let Some(source) = source.and_then(|id| sources.get(id)) {
                (smallest, largest) = lot_limits(source, policy)?;
                let cost = costs.by_source.get(&source.id).into_iter();
                steps.extend(cost.flat_map(|cost| &cost.operations).map(|row| {
                    let Some(center) = positions.get(&row.work_center_id) else {
                        unreachable!("work center {} must be in the list", row.work_center_id.0);
                    };
                    Step {
                        center: *center,
                        setup_s: row.setup_s,
                        run_rate: row.run_rate,
                        input_rate: row.input_rate,
                    }
                }));
            }
            goods.push(Good {
                item: name(&names.items, &node.item_id),
                site: name(&names.sites, &node.site_location_id),
                period_days: period_days(policy),
                smallest,
                largest,
                steps,
            });
        }
        Ok(Self {
            paths,
            goods,
            centers,
            preferred: costs.preferred.clone(),
            fractional: context.fractional().clone(),
            whole: snapshot.whole_items().into_iter().cloned().collect(),
        })
    }

    /// Whether the item has whole units, or nobody uses a part of a unit.
    ///
    /// `sold_in_parts` are the items with a sale of a part of a unit.
    pub(super) fn is_whole(&self, item: &ExtKey, sold_in_parts: &BTreeSet<ExtKey>) -> bool {
        self.whole.contains(item)
            || !(self.fractional.contains(item) || sold_in_parts.contains(item))
    }
}
