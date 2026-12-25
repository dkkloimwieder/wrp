//! Consistency checks for normalized snapshot rows and their relationships.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::{
    BomRevisionDef, DemandRef, EnabledSupply, ExtKey, ItemPlanningPolicy, ItemSource,
    LotSizingRule, NodeKey, OrderType, PlanError, PlanningMethod, PlanningSnapshot, PoolNodeKey,
    SourceType, SupplyOccurrence, SupplyRef, SupplyType, error, graph, lot_sizing, qty,
    schedule::CalendarIndex,
};

/// Validates a snapshot and checks its sourcing graph for cycles.
///
/// Checks run in a fixed order, with rows ordered by business key. Subsidiary
/// scope limits required policies and routes. Supplied rows must still satisfy
/// their own constraints and allocation references across the whole snapshot.
pub fn validate(snapshot: &PlanningSnapshot) -> Result<(), PlanError> {
    prepare(snapshot).map(|_| ())
}

/// Run the full validation and retain the calendar index and graph for planning.
pub(super) fn prepare(
    snapshot: &PlanningSnapshot,
) -> Result<(CalendarIndex<'_>, graph::SourcingGraph), PlanError> {
    if let Some(limit) = snapshot.max_plan_rows
        && limit < 1
    {
        return Err(error::invalid_snapshot("max_plan_rows", limit));
    }
    if !(snapshot.snapshot_date..=snapshot.calc_horizon_date)
        .contains(&snapshot.display_horizon_date)
    {
        return Err(error::invalid_snapshot(
            "planning horizon",
            (
                snapshot.snapshot_date,
                snapshot.display_horizon_date,
                snapshot.calc_horizon_date,
            ),
        ));
    }
    let calendars = CalendarIndex::new(snapshot)?;
    calendars.validate()?;
    if let Some(input) = &snapshot.capacity {
        input.validate_hours()?;
    }
    validate_master_data(snapshot, &calendars, |_| true, &mut stop)?;
    validate_occurrences(snapshot, &calendars)?;
    let graph = graph::build(snapshot)?;
    Ok((calendars, graph))
}

// Wait to report errors until every key has been seen so that multiple duplicates
// cannot change which error is returned when extraction order changes.
fn unique<K: Ord + Clone, V>(
    rows: impl Iterator<Item = (K, V)>,
    duplicate: impl FnOnce(&K) -> PlanError,
) -> Result<BTreeMap<K, V>, PlanError> {
    let mut index = BTreeMap::new();
    let repeated = rows
        .filter_map(|(key, row)| match index.entry(key) {
            Entry::Occupied(entry) => Some(entry.key().clone()),
            Entry::Vacant(entry) => {
                entry.insert(row);
                None
            }
        })
        .min();
    if let Some(key) = repeated {
        return Err(duplicate(&key));
    }
    Ok(index)
}

fn node(item: &ExtKey, site: &ExtKey) -> NodeKey {
    NodeKey {
        item_id: item.clone(),
        site_location_id: site.clone(),
    }
}

/// One invalid catalog record found by [catalog_faults].
#[derive(Debug)]
pub struct CatalogFault {
    /// Item and site that need the record.
    pub node: NodeKey,
    /// Invalid source or component line, or None for a fault of the item and site.
    pub record: Option<ExtKey>,
    /// The error that a run would report for this record.
    pub error: PlanError,
}

/// Collects the policy, source and BOM errors of every planned item.
///
/// Applies the rules of [validate] to a snapshot without operational rows,
/// but continues after each error. Reports a shared component line once, for
/// the first item and site that use it.
///
/// # Errors
///
/// Returns an error for duplicate keys, because the records are then ambiguous.
pub fn catalog_faults(snapshot: &PlanningSnapshot) -> Result<Vec<CatalogFault>, PlanError> {
    let mut faults = Vec::new();
    let calendars = CalendarIndex::new(snapshot)?;
    validate_master_data(
        snapshot,
        &calendars,
        |_| true,
        &mut |node, record, error| {
            faults.push(CatalogFault {
                node: node.clone(),
                record: record.cloned(),
                error,
            });
            Ok(())
        },
    )?;
    Ok(faults)
}

// Decides whether a check of the master data ends or continues after an error.
type Report<'a> = dyn FnMut(&NodeKey, Option<&ExtKey>, PlanError) -> Result<(), PlanError> + 'a;

fn stop(_: &NodeKey, _: Option<&ExtKey>, error: PlanError) -> Result<(), PlanError> {
    Err(error)
}

/// Checks the edited item and other routes affected by a change in the calculation horizon.
///
/// The two catalog snapshots must come from the same planning date, without
/// operational rows. Extraction checks cycles while computing each horizon.
/// Unchanged items remain available for component and transfer policy lookups.
/// For policy deletion pass no edited node.
/// Returns the edited and newly included sources for lot and operation checks.
pub fn validate_catalog_change<'a>(
    before: &PlanningSnapshot,
    after: &'a PlanningSnapshot,
    edited: Option<&NodeKey>,
) -> Result<Vec<&'a ItemSource>, PlanError> {
    let mut affected: BTreeSet<_> = edited.cloned().into_iter().collect();
    let previous = (before.calc_horizon_date != after.calc_horizon_date).then(|| {
        before
            .sources
            .iter()
            .map(|s| (&s.id, s))
            .collect::<BTreeMap<_, _>>()
    });
    let mut routes = Vec::new();
    for source in after.sources.iter().filter(|s| s.active) {
        let key = node(&source.item_id, &source.site_location_id);
        let included = graph::intersects_horizon(source, after);
        if Some(&key) != edited {
            let Some(old) = previous.as_ref().and_then(|map| map.get(&source.id)) else {
                continue;
            };
            if graph::intersects_horizon(old, before) == included
                && old.bom_revision_id == source.bom_revision_id
            {
                continue;
            }
            affected.insert(key);
        }
        if included {
            routes.push(source);
        }
    }
    validate_master_data(
        after,
        &CalendarIndex::new(after)?,
        |key| affected.contains(key),
        &mut stop,
    )?;
    Ok(routes)
}

fn validate_master_data(
    snapshot: &PlanningSnapshot,
    calendars: &CalendarIndex<'_>,
    affected: impl Fn(&NodeKey) -> bool,
    report: &mut Report<'_>,
) -> Result<(), PlanError> {
    let policies = unique(
        snapshot
            .policies
            .iter()
            .map(|p| (node(&p.item_id, &p.site_location_id), p)),
        |key| error::duplicate_key("policy", &ExtKey(format!("{key:?}"))),
    )?;
    let sources = unique(snapshot.sources.iter().map(|s| (&s.id, s)), |id| {
        error::duplicate_key("source", id)
    })?;
    let revisions = unique(snapshot.boms.iter().map(|b| (&b.id, b)), |id| {
        error::duplicate_key("BOM revision", id)
    })?;
    let whole_items = snapshot.whole_items();
    if !whole_items.is_empty() {
        validate_whole_units(snapshot, &whole_items)?;
    }
    unique(
        snapshot
            .boms
            .iter()
            .flat_map(|revision| &revision.components)
            .map(|line| (&line.bom_operation_line_id, ())),
        |id| error::duplicate_key("BOM operation line", id),
    )?;
    let foreign: BTreeSet<_> = snapshot
        .sites
        .iter()
        .filter(|s| {
            snapshot
                .scope_subsidiary_id
                .as_ref()
                .is_some_and(|scope| scope != &s.subsidiary_id)
        })
        .map(|s| &s.site_location_id)
        .collect();

    for (key, policy) in &policies {
        if affected(key)
            && let Err(error) = calendars
                .site(&key.site_location_id)
                .and_then(|_| validate_policy(key, policy))
        {
            report(key, None, error)?;
        }
    }

    // A stored source identifies a historical order, independent of current coverage.
    if let Some(id) = snapshot
        .supplies
        .iter()
        .filter_map(|receipt| {
            let source_id = receipt.item_source_id.as_ref()?;
            sources
                .get(source_id)
                .is_none_or(|s| {
                    s.item_id != receipt.node.item_id
                        || s.site_location_id != receipt.node.site_location_id
                })
                .then_some(&receipt.id)
        })
        .min()
    {
        return Err(error::invalid_snapshot("item_source_id", id));
    }

    let mut routes = BTreeMap::<NodeKey, Vec<&ItemSource>>::new();
    for source in sources.into_values() {
        let key = node(&source.item_id, &source.site_location_id);
        if !affected(&key) {
            continue;
        }
        if let Err(error) = validate_source(source, calendars) {
            report(&key, Some(&source.id), error)?;
        }
        // Retain neighboring sources outside the horizon for gap diagnostics.
        if source.active {
            routes.entry(key).or_default().push(source);
        }
    }

    let mut required: BTreeSet<_> = snapshot
        .demands
        .iter()
        .map(|row| &row.node)
        .chain(snapshot.supplies.iter().map(|row| &row.node))
        .chain(snapshot.opening_stock.iter().map(|row| &row.node))
        .chain(snapshot.blocked_inventory.iter().map(|row| &row.node))
        .map(|n| node(&n.item_id, &n.site_location_id))
        .collect();
    let mut checked_revisions = BTreeSet::new();
    for (key, policy) in &policies {
        if !affected(key) || foreign.contains(&key.site_location_id) {
            continue;
        }
        let candidates = routes.get(key).map(Vec::as_slice).unwrap_or_default();
        if policy.phantom {
            for source in candidates
                .iter()
                .filter(|s| s.source_type == SourceType::Make && s.yield_pct < Decimal::ONE_HUNDRED)
            {
                let error = error::phantom_yield(key.clone(), source.id.clone());
                report(key, Some(&source.id), error)?;
            }
        }
        if !policy.requires_route() {
            continue;
        }
        if let Err(error) = validate_coverage(snapshot, key, policy.phantom, candidates) {
            report(key, None, error)?;
        }
        // Only a source that a plan can use must fit the fixed batch.
        let fixed = policy.fixed_order_qty.filter(|_| {
            policy.whole_units
                && policy.replenishes_stock()
                && policy.lot_sizing_rule == LotSizingRule::Foq
        });
        for &source in candidates {
            if !graph::intersects_horizon(source, snapshot) {
                continue;
            }
            if let Some(fixed) = fixed
                && let Err(error) = lot_sizing::validate_batch(source, fixed)
            {
                report(key, Some(&source.id), error)?;
            }
            if let Some(origin) = &source.src_site_location_id {
                required.insert(node(&key.item_id, origin));
            }
            if source.source_type == SourceType::Make {
                // A shared revision can serve parents with different stock rates.
                let first = snapshot.snapshot_date;
                let day = first.max(source.effective_date.unwrap_or(first));
                let revision = match validate_make(key, source, day, &revisions) {
                    Ok(revision) => revision,
                    Err(error) => {
                        report(key, Some(&source.id), error)?;
                        continue;
                    }
                };
                if policy.replenishes_stock()
                    && let Some(input) = &snapshot.capacity
                    && let Err(error) = input.validate_route(&revision.id)
                {
                    report(key, Some(&source.id), error)?;
                }
                if checked_revisions.insert(&revision.id) {
                    validate_components(revision, &mut |line, error| {
                        report(key, Some(line), error)
                    })?;
                    required.extend(
                        revision
                            .components
                            .iter()
                            .map(|line| node(&line.component_item_id, &revision.site_location_id)),
                    );
                }
            }
        }
    }
    for key in required {
        if let Err(error) = calendars.site(&key.site_location_id) {
            report(&key, None, error)?;
        }
        if !foreign.contains(&key.site_location_id) && !policies.contains_key(&key) {
            report(&key, None, error::missing_policy(key.clone()))?;
        }
    }
    Ok(())
}

fn validate_coverage(
    snapshot: &PlanningSnapshot,
    key: &NodeKey,
    phantom: bool,
    candidates: &[&ItemSource],
) -> Result<(), PlanError> {
    if candidates.iter().any(|source| {
        (!phantom || source.source_type == SourceType::Make)
            && graph::intersects_horizon(source, snapshot)
    }) {
        return Ok(());
    }

    // Preserve the day-zero diagnostic, including neighboring agreements
    // outside the interval when there is no source on the first day.
    let day = snapshot.snapshot_date;
    let mut ids: Vec<_> = candidates
        .iter()
        .filter(|s| s.valid_on(day))
        .map(|s| s.id.clone())
        .collect();
    if ids.is_empty() {
        let before = candidates
            .iter()
            .filter(|s| s.expiration_date.is_some_and(|end| end < day))
            .max_by_key(|s| (s.expiration_date, &s.id));
        let after = candidates
            .iter()
            .filter(|s| s.effective_date.is_some_and(|start| start > day))
            .min_by_key(|s| (s.effective_date, &s.id));
        ids.extend(before.into_iter().chain(after).map(|s| s.id.clone()));
    }
    Err(error::missing_route(key.clone(), day, ids.into()))
}

// The unit type belongs to the item, so its rows cannot disagree.
fn validate_whole_units(
    snapshot: &PlanningSnapshot,
    whole_items: &BTreeSet<&ExtKey>,
) -> Result<(), PlanError> {
    let policies = snapshot.policies.iter();
    let policies = policies.map(|row| (&row.item_id, row.whole_units));
    let sources = snapshot.sources.iter();
    let sources = sources.map(|row| (&row.item_id, row.whole_units));
    let mixed = policies
        .chain(sources)
        .filter(|(item, whole)| !whole && whole_items.contains(item))
        .min();
    match mixed {
        Some((item, _)) => Err(error::invalid_snapshot("whole_units", item)),
        None => Ok(()),
    }
}

/// Items with whole units, for the checks of the operational rows.
struct WholeItems<'a>(BTreeSet<&'a ExtKey>);

impl WholeItems<'_> {
    fn check(
        &self,
        field: &'static str,
        value: Decimal,
        item: &ExtKey,
        record: impl fmt::Display,
    ) -> Result<(), PlanError> {
        // Most plans have no such item or only whole numbers. Then the search is not needed.
        if self.0.is_empty() || value.is_integer() || !self.0.contains(item) {
            return Ok(());
        }
        Err(error::fraction(field, value, item, record))
    }
}

/// Plain words for a record of an operational row.
struct Record<'a, T>(&'a T);

impl fmt::Display for Record<'_, DemandRef> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (name, id) = match self.0 {
            DemandRef::SalesOrderLine(id) => ("sales order line", id),
            DemandRef::SalesOrderLineRelease(id) => ("sales order line release", id),
            DemandRef::Forecast(id) => ("forecast", id),
            DemandRef::WorkOrderOperationLine(id) => ("work order input", id),
            DemandRef::TransferOrderLine(id) => ("transfer order line", id),
            DemandRef::FirmPlannedOrderLine(id) => ("firm planned order line", id),
            DemandRef::PlannedWorkOrder(id) | DemandRef::PlannedTransferOrder(id) => {
                return write!(f, "planned order {}", id.0);
            }
        };
        write!(f, "{name} {}", id.0)
    }
}

impl fmt::Display for Record<'_, SupplyOccurrence> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.0.supply_type {
            SupplyType::Inventory => "inventory",
            SupplyType::PurchaseOrderLine => "purchase order line",
            SupplyType::PurchaseOrderLineRelease => "purchase order line release",
            SupplyType::WorkOrder => "work order",
            SupplyType::TransferInTransit | SupplyType::TransferAwaitingDispatch => {
                "transfer order line"
            }
            SupplyType::FirmPlannedOrder => "firm planned order",
            SupplyType::PlannedOrder => "planned order",
        };
        write!(f, "{name} {}", self.0.id.0)
    }
}

fn validate_policy(key: &NodeKey, p: &ItemPlanningPolicy) -> Result<(), PlanError> {
    use LotSizingRule::{Foq, MinMax, Poq};
    let invalid = |field| error::invalid_snapshot(field, key);
    let whole = |field, value: Option<Decimal>| match value {
        Some(value) if p.whole_units && !value.is_integer() => {
            let record = format_args!("the policy at site {}", key.site_location_id.0);
            Err(error::fraction(field, value, &key.item_id, record))
        }
        _ => Ok(()),
    };
    if p.fixed_order_qty.is_some_and(|q| q <= Decimal::ZERO)
        || (p.lot_sizing_rule == Foq && p.fixed_order_qty.is_none())
    {
        return Err(invalid("fixed_order_qty"));
    }
    whole("fixed_order_qty", p.fixed_order_qty)?;
    if p.period_order_days == Some(0) || (p.lot_sizing_rule == Poq && p.period_order_days.is_none())
    {
        return Err(invalid("period_order_days"));
    }
    if p.safety_stock_qty < Decimal::ZERO {
        return Err(invalid("safety_stock_qty"));
    }
    whole("safety_stock_qty", Some(p.safety_stock_qty))?;
    if p.reorder_point_qty.is_some_and(|q| q < Decimal::ZERO)
        || (p.planning_method == PlanningMethod::Rop && p.reorder_point_qty.is_none())
    {
        return Err(invalid("reorder_point_qty"));
    }
    whole("reorder_point_qty", p.reorder_point_qty)?;
    if (p.lot_sizing_rule == MinMax && p.max_stock_qty.is_none())
        || p.max_stock_qty
            .zip(p.reorder_point_qty)
            .is_some_and(|(max, point)| max <= point)
    {
        return Err(invalid("max_stock_qty"));
    }
    whole("max_stock_qty", p.max_stock_qty)?;
    if (p.planning_method == PlanningMethod::Mrp && p.lot_sizing_rule == MinMax)
        || (p.planning_method == PlanningMethod::Rop && !matches!(p.lot_sizing_rule, Foq | MinMax))
    {
        return Err(invalid("lot_sizing_rule"));
    }
    if p.pool_isolated && p.planning_method == PlanningMethod::Rop {
        return Err(invalid("pool_isolated"));
    }
    Ok(())
}

fn validate_source(s: &ItemSource, calendars: &CalendarIndex<'_>) -> Result<(), PlanError> {
    if s.priority == 0 {
        return Err(error::invalid_snapshot("priority", &s.id));
    }
    if s.yield_pct <= Decimal::ZERO
        || s.yield_pct > Decimal::ONE_HUNDRED
        || (s.source_type != SourceType::Make && s.yield_pct != Decimal::ONE_HUNDRED)
    {
        return Err(error::invalid_snapshot("yield_pct", &s.id));
    }
    let valid_estimate = match (s.lead_time_fixed_days, s.lead_time_per_unit_days) {
        (None, None) => true,
        (Some(fixed), Some(per_unit)) => {
            s.source_type == SourceType::Make && fixed >= Decimal::ZERO && per_unit >= Decimal::ZERO
        }
        _ => false,
    };
    if !valid_estimate {
        return Err(error::invalid_snapshot("lead time estimate", &s.id));
    }
    if s.expiration_date
        .zip(s.effective_date)
        .is_some_and(|(end, start)| end < start)
    {
        return Err(error::invalid_snapshot("expiration_date", &s.id));
    }
    let no_bom = s.bom_id.is_none() && s.bom_revision_id.is_none();
    let valid = match s.source_type {
        SourceType::Buy => s.vendor_id.is_some() && s.src_site_location_id.is_none() && no_bom,
        SourceType::Make => {
            s.bom_id.is_some() && s.vendor_id.is_none() && s.src_site_location_id.is_none()
        }
        SourceType::Transfer => {
            s.src_site_location_id
                .as_ref()
                .is_some_and(|origin| origin != &s.site_location_id)
                && s.vendor_id.is_none()
                && no_bom
        }
    };
    if !valid {
        return Err(error::invalid_snapshot("source fields", &s.id));
    }
    calendars.site(&s.site_location_id)?;
    if let Some(origin) = &s.src_site_location_id {
        calendars.site(origin)?;
    }
    if let Some(id) = &s.vendor_calendar_id {
        calendars.calendar(id)?;
    }
    if s.active {
        lot_sizing::validate(s)?;
    } else {
        lot_sizing::validate_constraints(s)?;
    }
    Ok(())
}

fn validate_make<'a>(
    key: &NodeKey,
    source: &ItemSource,
    day: NaiveDate,
    revisions: &BTreeMap<&ExtKey, &'a BomRevisionDef>,
) -> Result<&'a BomRevisionDef, PlanError> {
    let revision = source
        .bom_revision_id
        .as_ref()
        .and_then(|id| revisions.get(id))
        .ok_or_else(|| error::missing_route(key.clone(), day, Box::new([source.id.clone()])))?;
    if Some(&revision.bom_id) != source.bom_id.as_ref()
        || revision.site_location_id != key.site_location_id
    {
        return Err(error::invalid_snapshot("bom_revision_id", &source.id));
    }
    let rate = source
        .parent_stock_rate
        .ok_or_else(|| error::invalid_snapshot("parent_stock_rate", &source.id))?;
    positive("parent_stock_rate", rate)?;
    Ok(revision)
}

fn validate_components(
    revision: &BomRevisionDef,
    report: &mut dyn FnMut(&ExtKey, PlanError) -> Result<(), PlanError>,
) -> Result<(), PlanError> {
    let mut lines: Vec<_> = revision.components.iter().collect();
    lines.sort_unstable_by_key(|line| {
        (
            &line.bom_operation_line_id,
            &line.component_item_id,
            line.quantity_per_unit,
            line.comp_rate,
            line.scrap_allowance_rate,
        )
    });
    for line in lines {
        for check in [
            positive("quantity_per_unit", line.quantity_per_unit),
            positive("comp_rate", line.comp_rate),
            nonnegative("scrap_allowance_rate", line.scrap_allowance_rate),
        ] {
            if let Err(error) = check {
                report(&line.bom_operation_line_id, error)?;
            }
        }
    }
    Ok(())
}

fn positive(field: &'static str, value: Decimal) -> Result<(), PlanError> {
    if value <= Decimal::ZERO {
        return Err(error::invalid_quantity(field, value.normalize()));
    }
    Ok(())
}

fn nonnegative(field: &'static str, value: Decimal) -> Result<(), PlanError> {
    if value < Decimal::ZERO {
        return Err(error::invalid_quantity(field, value.normalize()));
    }
    Ok(())
}

type Balance<'a> = (&'a PoolNodeKey, Decimal);

fn validate_enabled_supply(
    demand: &DemandRef,
    enabled: Option<&EnabledSupply>,
    supplies: &BTreeMap<SupplyRef, Balance<'_>>,
) -> Result<(), PlanError> {
    let required = match demand {
        DemandRef::WorkOrderOperationLine(_) => Some(SupplyType::WorkOrder),
        DemandRef::TransferOrderLine(_) => Some(SupplyType::TransferAwaitingDispatch),
        DemandRef::FirmPlannedOrderLine(_) => Some(SupplyType::FirmPlannedOrder),
        DemandRef::PlannedWorkOrder(_) | DemandRef::PlannedTransferOrder(_) => {
            return Err(error::invalid_snapshot("demand type", demand));
        }
        DemandRef::SalesOrderLine(_)
        | DemandRef::SalesOrderLineRelease(_)
        | DemandRef::Forecast(_) => None,
    };
    let invalid = || error::invalid_snapshot("enables_supply", demand);
    let (supply_type, id) = match enabled {
        Some(EnabledSupply::WorkOrder(id)) => (SupplyType::WorkOrder, id),
        Some(EnabledSupply::TransferAwaitingDispatch(id)) => {
            (SupplyType::TransferAwaitingDispatch, id)
        }
        Some(EnabledSupply::FirmPlannedOrder(id)) => (SupplyType::FirmPlannedOrder, id),
        None if required.is_none() => return Ok(()),
        None | Some(EnabledSupply::PlannedOrder(_)) => return Err(invalid()),
    };
    if required != Some(supply_type)
        || !supplies.contains_key(&SupplyRef::External {
            supply_type,
            id: id.clone(),
        })
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_expiring_stock(
    snapshot: &PlanningSnapshot,
    whole: &WholeItems<'_>,
) -> Result<(), PlanError> {
    let mut lots: Vec<_> = snapshot
        .opening_stock
        .iter()
        .flat_map(|stock| stock.expiring.iter().map(|lot| (&stock.node.item_id, lot)))
        .map(|(item, (id, lot))| (id, lot.last_usable_date, lot.free_qty, item))
        .collect();
    lots.sort_unstable();
    let mut previous = None;
    for (id, date, qty, item) in lots {
        positive("expiring.free_qty", qty)?;
        whole.check("free_qty", qty, item, format_args!("lot {}", id.0))?;
        if date < snapshot.snapshot_date
            || previous.is_some_and(|(other, last)| id == other && date != last)
        {
            return Err(error::invalid_snapshot("last_usable_date", id));
        }
        previous = Some((id, date));
    }
    Ok(())
}

fn supply_balances<'a>(
    snapshot: &'a PlanningSnapshot,
    calendars: &CalendarIndex<'_>,
    whole: &WholeItems<'_>,
) -> Result<BTreeMap<SupplyRef, Balance<'a>>, PlanError> {
    let receipts = unique(
        snapshot
            .supplies
            .iter()
            .map(|s| ((s.supply_type, &s.id), s)),
        |key| error::duplicate_key("supply", &ExtKey(format!("{key:?}"))),
    )?;
    // Both reserved stock classes use one permanent inventory ID namespace.
    let inventory = snapshot
        .opening_stock
        .iter()
        .flat_map(|stock| {
            stock
                .hard_inventory
                .iter()
                .map(|(id, qty)| (id, (&stock.node, *qty)))
        })
        .chain(
            snapshot
                .blocked_inventory
                .iter()
                .map(|row| (&row.inventory_id, (&row.node, row.quantity))),
        );
    let inventory = unique(inventory, |id| error::duplicate_key("inventory", id))?;

    let mut free: Vec<_> = snapshot
        .opening_stock
        .iter()
        .map(|s| (&s.node, s.free_qty))
        .collect();
    free.sort_unstable();
    for (node, qty) in free {
        nonnegative("free_qty", qty)?;
        let record = format_args!("the stock at site {}", node.site_location_id.0);
        whole.check("free_qty", qty, &node.item_id, record)?;
    }
    validate_expiring_stock(snapshot, whole)?;

    let mut balances = BTreeMap::new();
    for (id, (node, qty)) in inventory {
        nonnegative("inventory quantity", qty)?;
        let record = format_args!("inventory {}", id.0);
        whole.check("quantity", qty, &node.item_id, record)?;
        balances.insert(
            SupplyRef::HardInventory {
                inventory_id: id.clone(),
            },
            (node, qty),
        );
    }
    let dispatches: BTreeSet<_> = snapshot
        .demands
        .iter()
        .filter_map(|d| Some((d.enables_supply.as_ref()?, &d.node.site_location_id)))
        .filter(|(order, _)| snapshot.retained_orders.contains(*order))
        .collect();
    for ((supply_type, id), receipt) in receipts {
        if matches!(
            supply_type,
            SupplyType::Inventory | SupplyType::PlannedOrder
        ) {
            return Err(error::invalid_snapshot("supply type", id));
        }
        if let Some(id) = &receipt.vendor_calendar_id {
            calendars.calendar(id)?;
        }
        let transfer = matches!(
            supply_type,
            SupplyType::TransferInTransit | SupplyType::TransferAwaitingDispatch
        ) || (supply_type == SupplyType::FirmPlannedOrder
            && receipt.firm_planned_order_type == Some(OrderType::Transfer));
        if let Some(origin) = &receipt.src_site_location_id {
            calendars.site(origin)?;
            // A retained job can have no inputs. A transfer still needs dispatch.
            if transfer
                && let Some(order) = receipt.dependent_order()
                && snapshot.retained_orders.contains(&order)
                && !dispatches.contains(&(&order, origin))
            {
                return Err(error::invalid_snapshot("retained transfer dispatch", id));
            }
        } else if transfer {
            return Err(error::missing_calendar("dispatch site", id));
        }
        for (field, qty) in [
            ("remaining_qty", receipt.remaining_qty),
            ("received_qty", receipt.received_qty),
            ("withheld_qty", receipt.withheld_qty),
        ] {
            nonnegative(field, qty)?;
            whole.check(field, qty, &receipt.node.item_id, Record(receipt))?;
        }
        if let Some(start) = receipt.start_qty {
            whole.check("start_qty", start, &receipt.node.item_id, Record(receipt))?;
        }
        if receipt.started && supply_type != SupplyType::WorkOrder {
            return Err(error::invalid_snapshot("started", id));
        }
        balances.insert(
            SupplyRef::External {
                supply_type,
                id: id.clone(),
            },
            (&receipt.node, receipt.remaining_qty),
        );
    }
    Ok(balances)
}

fn validate_occurrences(
    snapshot: &PlanningSnapshot,
    calendars: &CalendarIndex<'_>,
) -> Result<(), PlanError> {
    let whole = WholeItems(snapshot.whole_items());
    let mut supplies = supply_balances(snapshot, calendars, &whole)?;
    let demands = unique(snapshot.demands.iter().map(|d| (&d.demand, d)), |key| {
        error::duplicate_key("demand", &ExtKey(format!("{key:?}")))
    })?;
    let mut needs = BTreeMap::new();
    let mut buckets = BTreeSet::new();
    for (&id, row) in &demands {
        nonnegative("fulfilled_qty", row.fulfilled_qty)?;
        let item = &row.node.item_id;
        whole.check("fulfilled_qty", row.fulfilled_qty, item, Record(id))?;
        if !row.fulfilled_qty.is_zero()
            && !matches!(
                id,
                DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_)
            )
        {
            return Err(error::invalid_snapshot("fulfilled_qty", id));
        }
        let forecast = matches!(id, DemandRef::Forecast(_));
        if forecast || !row.fulfilled_qty.is_zero() {
            nonnegative("demand quantity", row.quantity)?;
        } else {
            positive("demand quantity", row.quantity)?;
        }
        whole.check("quantity", row.quantity, item, Record(id))?;
        validate_enabled_supply(id, row.enables_supply.as_ref(), &supplies)?;
        if let Some(parent) = &row.parent
            && !demands.contains_key(parent)
        {
            return Err(error::invalid_snapshot("parent", id));
        }
        if forecast {
            // One scenario per snapshot (section 3.1). Operational reservations
            // cannot name a forecast as their demand endpoint.
            if !buckets.insert((&row.node, row.need_date)) {
                return Err(error::invalid_snapshot("duplicate forecast bucket", id));
            }
        } else {
            needs.insert(id, (&row.node, row.quantity));
        }
    }
    validate_allocations(snapshot, &whole, &mut supplies, &mut needs)?;
    validate_history(snapshot)
}

fn validate_history(snapshot: &PlanningSnapshot) -> Result<(), PlanError> {
    let Some(history) = &snapshot.history else {
        return Ok(());
    };
    let orders = unique(history.orders.iter().map(|row| (&row.supply, row)), |key| {
        error::duplicate_key("past order", &ExtKey(format!("{key:?}")))
    })?;
    for (key, order) in orders {
        nonnegative("early_units", order.early_units)?;
        for part in &order.early_parts {
            positive("early part quantity", part.quantity)?;
        }
        if order.origin.number == 0 {
            return Err(error::invalid_snapshot("lot number in the group", key));
        }
    }
    Ok(())
}

fn validate_allocations(
    snapshot: &PlanningSnapshot,
    whole: &WholeItems<'_>,
    supplies: &mut BTreeMap<SupplyRef, Balance<'_>>,
    demands: &mut BTreeMap<&DemandRef, Balance<'_>>,
) -> Result<(), PlanError> {
    // Portions of a split line share an ID. Include both endpoints and the
    // quantity so the first failing portion is independent of input order.
    let mut portions: Vec<_> = snapshot.hard_allocations.iter().collect();
    portions.sort_unstable_by_key(|a| (&a.allocation_line_id, &a.supply, &a.demand, a.open_qty));
    for a in portions {
        positive("open_qty", a.open_qty)?;
        let invalid = |field| error::invalid_snapshot(field, &a.allocation_line_id);
        let (origin, supply) = supplies
            .get_mut(&a.supply)
            .ok_or_else(|| invalid("allocation supply"))?;
        let record = format_args!("allocation line {}", a.allocation_line_id.0);
        whole.check("open_qty", a.open_qty, &origin.item_id, record)?;
        let (destination, demand) = demands
            .get_mut(&a.demand)
            .ok_or_else(|| invalid("allocation demand"))?;
        if origin != destination {
            return Err(invalid("allocation item, site or pool"));
        }
        // Subtract from both balances instead of summing beyond Decimal::MAX.
        if a.open_qty > *supply {
            return Err(error::invalid_snapshot(
                "supply allocation total",
                &a.supply,
            ));
        }
        if a.open_qty > *demand {
            return Err(error::invalid_snapshot(
                "demand allocation total",
                &a.demand,
            ));
        }
        *supply = qty::checked_sub(*supply, a.open_qty)?;
        *demand = qty::checked_sub(*demand, a.open_qty)?;
    }
    Ok(())
}
