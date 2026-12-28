//! Last planning day needed to release every order inside the display horizon.
//!
//! The date extends the display horizon along the sourcing graph by the lead
//! times of each level. It depends only on policies, sources, BOMs and calendars.
//! Demand and stock have no influence.

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};

use crate::{
    ExtKey, ItemSource, LotSizingRule, NodeKey, PlanError, PlanningSnapshot, SourceType, error,
    graph, schedule::CalendarIndex,
};

// Carry both starts through the whole chain. A need after the first delivery
// can still require a release in the display window until the second delivery.
#[derive(Clone, Copy)]
struct Dates {
    at_boundary_date: NaiveDate,
    // None means the hypothetical later start has no known delivery bound.
    after_boundary_date: Option<NaiveDate>,
}

impl Dates {
    fn latest(self, other: Self) -> Self {
        Self {
            at_boundary_date: self.at_boundary_date.max(other.at_boundary_date),
            after_boundary_date: self
                .after_boundary_date
                .zip(other.after_boundary_date)
                .map(|(a, b)| a.max(b)),
        }
    }
}

/// An item and site whose route has no valid schedule.
#[derive(Debug)]
pub struct RouteFault {
    /// Item and site that stay without a lead time.
    pub node: NodeKey,
    /// Failing source. Without one, the grouping period exceeds the date range.
    pub source_id: Option<ExtKey>,
    /// Error that stops a run.
    pub error: PlanError,
}

// A break in source coverage with a known next effective date.
#[derive(Debug)]
struct Gap {
    start: NaiveDate,
    next: NaiveDate,
}

/// Breaks in source coverage by item and site.
#[derive(Debug)]
pub struct Gaps(BTreeMap<NodeKey, Vec<Gap>>);

/// Returns whether an active source is valid on a day from `start` through `end`.
pub fn enters(source: &ItemSource, start: NaiveDate, end: NaiveDate) -> bool {
    source.active
        && source.effective_date.is_none_or(|d| d <= end)
        && source.expiration_date.is_none_or(|d| d >= start)
}

/// Finds the breaks in the sources of each item and site that needs a route.
///
/// Pass every source, including those that start after the horizon.
pub fn gaps(snapshot: &PlanningSnapshot, sources: &[ItemSource]) -> Gaps {
    // Merge overlapping and consecutive periods before scheduling any route.
    let mut periods = BTreeMap::new();
    for source in sources {
        if source.active
            && source
                .expiration_date
                .is_none_or(|end| end >= snapshot.snapshot_date)
        {
            periods
                .entry((&source.item_id, &source.site_location_id))
                .or_insert_with(Vec::new)
                .push(source);
        }
    }
    let mut gaps = BTreeMap::new();
    for policy in snapshot.policies.iter().filter(|p| p.requires_route()) {
        let Some(routes) = periods.get_mut(&(&policy.item_id, &policy.site_location_id)) else {
            continue;
        };
        if policy.phantom {
            routes.retain(|s| s.source_type == SourceType::Make);
        }
        if routes.len() < 2 {
            continue;
        }
        routes.sort_unstable_by_key(|s| s.effective_date);
        let mut through = routes[0].expiration_date;
        for source in &routes[1..] {
            let Some(end) = through else { break };
            if let Some(start) = end.succ_opt()
                && let Some(next) = source.effective_date
                && start < next
            {
                let node = NodeKey {
                    item_id: policy.item_id.clone(),
                    site_location_id: policy.site_location_id.clone(),
                };
                gaps.entry(node)
                    .or_insert_with(Vec::new)
                    .push(Gap { start, next });
            }
            through = source.expiration_date.map(|date| date.max(end));
        }
    }
    Gaps(gaps)
}

/// Calculates the last planning day for the sources that apply so far.
///
/// Every source of the snapshot must [enter](enters) the interval that ends on
/// the calculation date of the snapshot. A longer result can bring in another
/// source. Repeat the calculation until no further source enters.
///
/// With `failed`, an item without a valid schedule is recorded there and does
/// not extend the result. Without it, the first such item is an error.
///
/// # Errors
///
/// Returns an error for a sourcing cycle, a missing or repeated calendar, a
/// route without a schedule or a date outside the supported range.
pub fn calculate(
    snapshot: &PlanningSnapshot,
    gaps: &Gaps,
    mut failed: Option<&mut Vec<RouteFault>>,
) -> Result<NaiveDate, PlanError> {
    let graph = graph::build(snapshot)?;
    let calendars = CalendarIndex::new(snapshot)?;
    let policies: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .filter(|p| p.replenishes_stock())
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect();
    let revisions: BTreeMap<_, _> = snapshot.boms.iter().map(|r| (&r.id, r)).collect();
    let mut sources = BTreeMap::new();
    for source in &snapshot.sources {
        sources
            .entry((&source.item_id, &source.site_location_id))
            .or_insert_with(Vec::new)
            .push(source);
    }
    let boundary = Dates {
        at_boundary_date: snapshot.display_horizon_date,
        after_boundary_date: Some(
            snapshot
                .display_horizon_date
                .succ_opt()
                .ok_or_else(error::horizon_out_of_range)?,
        ),
    };
    // Component availability gates production, and origin availability gates
    // dispatch. Reverse graph order visits every child before its parents.
    let mut horizons = BTreeMap::new();
    let mut latest = boundary;
    for node in graph.order.iter().rev() {
        // A run stops at the first error. An edit collects one for each source.
        // The item then counts as held, without a route or a lead of its own.
        let mut held = false;
        let mut report = |source: Option<&ExtKey>, error| {
            let Some(failed) = failed.as_deref_mut() else {
                return Err(error);
            };
            held = true;
            failed.push(RouteFault {
                node: node.clone(),
                source_id: source.cloned(),
                error,
            });
            Ok(())
        };
        let key = (&node.item_id, &node.site_location_id);
        let mut end = boundary;
        let mut gap_limit = snapshot.display_horizon_date;
        let node_gaps = gaps.0.get(node);
        if let (Some(policy), Some(routes)) = (policies.get(&key), sources.get(&key)) {
            for source in routes {
                // A purchase that arrives early is ordered early too.
                let processing = match source.source_type {
                    SourceType::Buy => policy
                        .gr_processing_days
                        .saturating_add(policy.order_early_days),
                    SourceType::Make | SourceType::Transfer => policy.gr_processing_days,
                };
                // Only the inputs of this route can delay its release.
                let start = if let Some(origin) = &source.src_site_location_id {
                    // An origin outside the planning scope has no local dependencies.
                    horizons
                        .get(&(&node.item_id, origin))
                        .copied()
                        .unwrap_or(boundary)
                } else if let Some(id) = &source.bom_revision_id {
                    revisions[id]
                        .components
                        .iter()
                        .map(|line| horizons[&(&line.component_item_id, &node.site_location_id)])
                        .fold(boundary, Dates::latest)
                } else {
                    boundary
                };
                let scheduled = calendars.for_source(source).and_then(|route| {
                    // Only this node's lead from the display date qualifies a gap.
                    // The ordinary horizon still includes dependencies and the fence.
                    if node_gaps.is_some() {
                        let unfenced = route.forward(snapshot.display_horizon_date, 0)?;
                        gap_limit = gap_limit.max(unfenced.receipt_date);
                    }
                    let order = route.schedule_release(
                        start.at_boundary_date,
                        processing,
                        policy.planning_time_fence_days,
                    )?;
                    Ok((route, order))
                });
                let (route, order) = match scheduled {
                    Ok(scheduled) => scheduled,
                    Err(error) => {
                        report(Some(&source.id), error)?;
                        continue;
                    }
                };
                end = end.latest(Dates {
                    at_boundary_date: order.available_date,
                    after_boundary_date: start.after_boundary_date.and_then(|date| {
                        route.demand_limit(date.max(order.release_date), processing)
                    }),
                });
            }
            // The group and the POQ window start together. Cover the longer one.
            let days = match policy.lot_sizing_rule {
                LotSizingRule::Poq => policy
                    .period_order_days
                    .unwrap_or_default()
                    .max(policy.combine_days),
                LotSizingRule::L4l if policy.mrp_enabled() => policy.combine_days,
                _ => 0,
            };
            if days > 1 {
                let extra = Days::new(days.saturating_sub(1).into());
                match end.at_boundary_date.checked_add_days(extra) {
                    Some(date) => end.at_boundary_date = date,
                    None => report(None, error::horizon_out_of_range())?,
                }
                end.after_boundary_date = end
                    .after_boundary_date
                    .and_then(|date| date.checked_add_days(extra));
            }
        } else {
            // Phantoms pass component dates through without scheduling a lot.
            end = graph.nodes[node]
                .children
                .iter()
                .map(|child| horizons[&(&child.item_id, &child.site_location_id)])
                .fold(boundary, Dates::latest);
        }
        if held {
            end = boundary;
            gap_limit = snapshot.display_horizon_date;
        }
        // A phantom has no lead of its own, so its limit stays at the display date.
        if let Some(gaps) = node_gaps {
            for gap in gaps.iter().take_while(|g| g.start <= gap_limit) {
                end.at_boundary_date = end.at_boundary_date.max(gap.next);
            }
        }
        latest = latest.latest(end);
        horizons.insert(key, end);
    }
    // Apply the inclusive cutoff only once. Passing a weekend deadline to
    // the next route as a start would move it to the next working week.
    let last_need = latest
        .after_boundary_date
        .and_then(|date| date.pred_opt())
        .unwrap_or(NaiveDate::MAX);
    Ok(latest.at_boundary_date.max(last_need))
}

/// Calculates the calculation horizon of a run on `start` that shows plans through `display`.
///
/// The snapshot must contain the sources of the whole interval with their BOM
/// revisions. The three dates stored in the snapshot are ignored. A make
/// source without a revision does not extend the result. If the result lies
/// after the last day that the snapshot covers, read a longer range and repeat.
///
/// # Errors
///
/// Returns the same errors as [calculate].
pub fn calculation_horizon(
    snapshot: &PlanningSnapshot,
    start: NaiveDate,
    display: NaiveDate,
) -> Result<NaiveDate, PlanError> {
    let mut routes = Routes::new(snapshot);
    routes.horizon(start, display)
}

/// Calculates the horizon for many pairs of start and display dates.
///
/// Returns the results of [calculation_horizon] in the same order, but copies
/// the master data only once.
///
/// # Errors
///
/// Returns the first error of [calculation_horizon].
pub fn calculation_horizons(
    snapshot: &PlanningSnapshot,
    days: impl IntoIterator<Item = (NaiveDate, NaiveDate)>,
) -> Result<Vec<NaiveDate>, PlanError> {
    let mut routes = Routes::new(snapshot);
    days.into_iter()
        .map(|(start, display)| routes.horizon(start, display))
        .collect()
}

// Master data of one snapshot with changing dates.
struct Routes<'a> {
    all: &'a [ItemSource],
    // Its sources are those that enter the current interval.
    snapshot: PlanningSnapshot,
}

impl<'a> Routes<'a> {
    fn new(snapshot: &'a PlanningSnapshot) -> Self {
        Self {
            all: &snapshot.sources,
            snapshot: PlanningSnapshot {
                open_order_tolerance_days: None,
                combine_start: Default::default(),
                round_up_small_needs: false,
                max_plan_rows: None,
                capacity: None,
                snapshot_date: snapshot.snapshot_date,
                display_horizon_date: snapshot.display_horizon_date,
                calc_horizon_date: snapshot.calc_horizon_date,
                common_pool_id: snapshot.common_pool_id.clone(),
                scope_subsidiary_id: snapshot.scope_subsidiary_id.clone(),
                sites: snapshot.sites.clone(),
                calendars: snapshot.calendars.clone(),
                policies: snapshot.policies.clone(),
                sources: Vec::new(),
                boms: snapshot.boms.clone(),
                opening_stock: Vec::new(),
                blocked_inventory: Vec::new(),
                supplies: Vec::new(),
                demands: Vec::new(),
                hard_allocations: Vec::new(),
                retained_orders: Default::default(),
            },
        }
    }

    fn horizon(&mut self, start: NaiveDate, display: NaiveDate) -> Result<NaiveDate, PlanError> {
        self.snapshot.snapshot_date = start;
        self.snapshot.display_horizon_date = display;
        self.snapshot.calc_horizon_date = display;
        self.snapshot.sources.clear();
        let gaps = gaps(&self.snapshot, self.all);
        let mut pending: Vec<_> = self.all.iter().collect();
        // Extraction runs the same loop, with a query for the new BOMs in each pass.
        loop {
            let end = self.snapshot.calc_horizon_date;
            let mut entered = false;
            for source in pending.extract_if(.., |s| enters(s, start, end)) {
                entered = true;
                if source.source_type != SourceType::Make || source.bom_revision_id.is_some() {
                    self.snapshot.sources.push(source.clone());
                }
            }
            if !entered {
                return Ok(end);
            }
            self.snapshot.calc_horizon_date = calculate(&self.snapshot, &gaps, None)?;
        }
    }
}
