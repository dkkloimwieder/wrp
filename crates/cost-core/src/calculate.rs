//! Checks of the cost data and the calculation from the lowest level up.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::{
    BomComponentLine, ExtKey, ItemSource, NodeKey, PlanError, PlanningSnapshot, SourceType,
    qty::{RequirementBasis, component_basis},
};
use rust_decimal::Decimal;

use crate::{
    ComponentRef, Cost, CostErrors, CostFault, CostFaultCode, CostInput, ItemAtSite, ItemRef, Name,
    Names, OperationCost, OperationRef, PartUse, RawOperation, SiteRef, SourceCost, StandardCosts,
    USED_BY_LIMIT, WorkCenterRef,
    error::name_list,
    routes::{Dependencies, Routes, node},
};

const SECONDS_PER_HOUR: Decimal = Decimal::from_parts(3600, 0, 0, false, 0);
// item_standard_cost keeps 18 digits before the decimal point.
const COST_LIMIT: Decimal = Decimal::from_parts(0xa764_0000, 0x0de0_b6b3, 0, false, 0);

/// Calculates every active source in the cost interval of the snapshot.
///
/// The interval runs from `snapshot_date` to `calc_horizon_date`. Use the same
/// day twice for the cost on one date. The calculation reads the policies,
/// sources and BOM revisions of the snapshot. It needs no calendars, stock or
/// orders. The keys of sources and revisions must be unique.
///
/// The standard cost of an item at a site comes from the source with the lowest
/// priority number and then the smallest key among the sources that
/// [mrp_core::sources_for] returns for the first day. Other sources of the
/// interval have their own cost in [StandardCosts::by_source].
///
/// A phantom adds only its parts. Only its make sources count, and its
/// operations need no rates.
///
/// # Errors
///
/// Returns all problems of the interval together, including those of items that
/// nobody uses. An item that only depends on a faulty item adds no problem.
///
/// # Panics
///
/// Panics if two sources share a key, or if a source without a problem has no cost.
pub fn standard_costs(
    snapshot: &PlanningSnapshot,
    input: &CostInput,
) -> Result<StandardCosts, CostErrors> {
    let routes = Routes::new(snapshot);
    let mut dependencies = routes.dependencies();
    let mut check = Check {
        snapshot,
        input,
        routes: &routes,
        faults: BTreeSet::new(),
    };
    check.sources(&dependencies);
    let (order, cycles) = dependencies.sort();
    for cycle in &cycles {
        check.cycle(cycle);
    }
    let mut faults = check.faults;

    let mut calculation = Calculation {
        input,
        routes: &routes,
        standard: BTreeMap::new(),
    };
    let mut result = StandardCosts::default();
    for item in &order {
        for source in &routes.sources[item] {
            match calculation.source(item, source) {
                Ok(cost) => {
                    result.by_source.insert(source.id.clone(), cost);
                }
                Err(Stop::Missing) => {}
                Err(Stop::OutOfRange) => {
                    faults.insert(source_fault(
                        &input.names,
                        CostFaultCode::CostOutOfRange,
                        source,
                        "has a cost outside the supported range. Check quantities, rates and unit costs",
                    ));
                }
            }
        }
        if let Some(source) = routes.preferred(item) {
            result.preferred.insert(item.clone(), source.id.clone());
            if let Some(cost) = result.by_source.get(&source.id) {
                calculation.standard.insert(item.clone(), cost.cost);
            }
        }
    }
    if !faults.is_empty() {
        return Err(CostErrors::new(faults.into_iter().collect()));
    }
    let expected: usize = routes.sources.values().map(Vec::len).sum();
    assert_eq!(
        result.by_source.len(),
        expected,
        "every source without a fault must have a cost"
    );
    Ok(result)
}

fn positive(value: Option<Decimal>) -> Option<Decimal> {
    value.filter(|n| *n > Decimal::ZERO)
}

fn nonnegative(value: Option<Decimal>) -> Option<Decimal> {
    value.filter(|n| *n >= Decimal::ZERO)
}

fn number_and_name(names: &BTreeMap<ExtKey, Name>, key: &ExtKey) -> (String, Option<String>) {
    match names.get(key) {
        Some(known) => (known.number.clone(), known.name.clone()),
        None => (key.0.clone(), None),
    }
}

fn place(names: &Names, node: &NodeKey) -> ItemAtSite {
    let (item, item_name) = number_and_name(&names.items, &node.item_id);
    let (site, site_name) = number_and_name(&names.sites, &node.site_location_id);
    ItemAtSite {
        item: ItemRef {
            item,
            item_name,
            item_id: node.item_id.clone(),
        },
        site: SiteRef {
            site,
            site_name,
            site_location_id: node.site_location_id.clone(),
        },
    }
}

fn work_center(names: &Names, key: &ExtKey) -> WorkCenterRef {
    let (work_center, work_center_name) = number_and_name(&names.work_centers, key);
    WorkCenterRef {
        work_center,
        work_center_name,
        work_center_id: key.clone(),
    }
}

fn at(code: CostFaultCode, place: ItemAtSite, message: String) -> CostFault {
    CostFault {
        item: Some(place.item),
        site: Some(place.site),
        ..CostFault::new(code, message)
    }
}

fn source_fault(
    names: &Names,
    code: CostFaultCode,
    source: &ItemSource,
    reason: &str,
) -> CostFault {
    let place = place(names, &node(&source.item_id, &source.site_location_id));
    let message = format!(
        "Source {} of item {} at site {} {reason}.",
        source.id.0, place.item.item, place.site.site
    );
    CostFault {
        item_source_id: Some(source.id.clone()),
        ..at(code, place, message)
    }
}

// Numbers are sorted, so equal items at two sites are neighbors.
fn numbers(users: &[ItemAtSite]) -> Vec<&str> {
    let mut numbers: Vec<_> = users.iter().map(|u| u.item.item.as_str()).collect();
    numbers.dedup();
    numbers
}

struct Check<'a> {
    snapshot: &'a PlanningSnapshot,
    input: &'a CostInput,
    routes: &'a Routes<'a>,
    faults: BTreeSet<CostFault>,
}

impl<'a> Check<'a> {
    fn place(&self, node: &NodeKey) -> ItemAtSite {
        place(&self.input.names, node)
    }

    fn period(&self) -> String {
        let (from, through) = (self.snapshot.snapshot_date, self.snapshot.calc_horizon_date);
        if from == through {
            format!("on {from}")
        } else {
            format!("from {from} through {through}")
        }
    }

    fn add_source(&mut self, code: CostFaultCode, source: &ItemSource, reason: &str) {
        self.faults
            .insert(source_fault(&self.input.names, code, source, reason));
    }

    fn sources(&mut self, dependencies: &Dependencies) {
        let mut missing = BTreeSet::new();
        // One operation for each work center without a complete rate.
        let mut unrated = BTreeMap::new();
        for (item, sources) in &self.routes.sources {
            for source in sources {
                let origin = &source.src_site_location_id;
                match (source.source_type, origin) {
                    (SourceType::Buy, _) => {
                        if nonnegative(self.input.price(source)).is_none() {
                            self.unit_cost(item, dependencies);
                        }
                    }
                    (SourceType::Transfer, Some(origin)) => {
                        missing.insert(node(&source.item_id, origin));
                    }
                    (SourceType::Transfer, None) => {
                        self.add_source(CostFaultCode::InvalidSource, source, "has no sending site")
                    }
                    (SourceType::Make, _) => {
                        self.make(item, source, &mut missing, &mut unrated);
                    }
                }
            }
        }
        for item in missing {
            if !self.routes.sources.contains_key(&item) {
                self.missing_source(&item, dependencies);
            }
        }
        for (center, (operation, site)) in unrated {
            let center = work_center(&self.input.names, center);
            let message = format!(
                "Work center {} at site {} needs labor_rate and overhead_rate. For example, operation {} uses it.",
                center.work_center, site.site, operation.operation
            );
            self.faults.insert(CostFault {
                site: Some(site),
                work_center: Some(center),
                operation: Some(operation),
                ..CostFault::new(CostFaultCode::MissingRate, message)
            });
        }
    }

    // Lists the assemblies in the fault and returns the text for the message.
    fn users(
        &self,
        item: &NodeKey,
        dependencies: &Dependencies,
    ) -> (Vec<ItemAtSite>, usize, String) {
        let mut users: Vec<_> = dependencies
            .assemblies(item)
            .into_iter()
            .map(|user| self.place(user))
            .collect();
        users.sort_unstable();
        let total = users.len();
        let names = numbers(&users);
        let text = if names.is_empty() {
            "No assembly uses it.".into()
        } else {
            format!("Used by: {}.", name_list(&names))
        };
        users.truncate(USED_BY_LIMIT);
        (users, total, text)
    }

    fn unit_cost(&mut self, node: &NodeKey, dependencies: &Dependencies) {
        let (used_by, total, usage) = self.users(node, dependencies);
        let place = self.place(node);
        let message = format!(
            "Purchased item {} at site {} needs unit_cost. {usage}",
            place.item.item, place.site.site
        );
        self.faults.insert(CostFault {
            used_by,
            used_by_total: Some(total),
            ..at(CostFaultCode::MissingUnitCost, place, message)
        });
    }

    fn missing_source(&mut self, node: &NodeKey, dependencies: &Dependencies) {
        let (used_by, total, usage) = self.users(node, dependencies);
        let place = self.place(node);
        let needed = if self.routes.is_phantom(node) {
            "make source"
        } else {
            "source"
        };
        let mut message = format!(
            "Item {} has no {needed} at site {} {}.",
            place.item.item,
            place.site.site,
            self.period()
        );
        if total > 0 {
            message += &format!(" {usage}");
        }
        let receivers: Vec<_> = dependencies
            .receivers(node)
            .map(|user| self.place(user).site.site)
            .collect();
        if !receivers.is_empty() {
            let receivers: Vec<_> = receivers.iter().map(String::as_str).collect();
            message += &format!(" Transferred to: {}.", name_list(&receivers));
        }
        self.faults.insert(CostFault {
            used_by,
            used_by_total: Some(total),
            ..at(CostFaultCode::MissingSource, place, message)
        });
    }

    fn make(
        &mut self,
        item: &NodeKey,
        source: &ItemSource,
        used: &mut BTreeSet<NodeKey>,
        unrated: &mut BTreeMap<&'a ExtKey, (OperationRef, SiteRef)>,
    ) {
        let phantom = self.routes.is_phantom(item);
        let percent = source.item_yield();
        if percent <= Decimal::ZERO || percent > Decimal::ONE_HUNDRED {
            let reason = "needs operation_yield_pct above 0 and at most 100";
            self.add_source(CostFaultCode::InvalidSource, source, reason);
        } else if phantom && percent != Decimal::ONE_HUNDRED {
            let reason = "belongs to a phantom and needs operation_yield_pct 100";
            self.add_source(CostFaultCode::InvalidSource, source, reason);
        }
        if positive(source.parent_stock_rate).is_none() {
            let reason = "has no conversion from the stock unit";
            self.add_source(CostFaultCode::InvalidSource, source, reason);
        }
        let Some(revision) = self.routes.revision(source) else {
            let reason = format!("needs exactly one active BOM revision {}", self.period());
            self.add_source(CostFaultCode::MissingRevision, source, &reason);
            return;
        };
        for line in &revision.components {
            let child = node(&line.component_item_id, &source.site_location_id);
            if line.quantity_per_unit <= Decimal::ZERO
                || line.comp_rate <= Decimal::ZERO
                || !mrp_core::qty::valid_yield(line.component_yield_pct)
            {
                self.component(item, line);
            }
            used.insert(child);
        }
        if phantom {
            return;
        }
        let input = self.input;
        let operations = input.operations.get(&revision.id);
        let operations = operations.map_or(&[][..], Vec::as_slice);
        if operations.is_empty() {
            let reason = "has no active operation";
            self.add_source(CostFaultCode::MissingOperation, source, reason);
        }
        let site = self.place(item).site;
        for operation in operations {
            self.operation(operation, &site);
            let rate = input.rates.get(&operation.work_center_id);
            if rate
                .is_none_or(|r| nonnegative(r.labor).is_none() || nonnegative(r.overhead).is_none())
            {
                let example = (reference(operation), site.clone());
                let known = unrated
                    .entry(&operation.work_center_id)
                    .or_insert_with(|| example.clone());
                if example < *known {
                    *known = example;
                }
            }
        }
        if operations.iter().any(|o| positive(o.setup_s).is_some())
            && positive(input.standard_lots.get(&source.id).copied()).is_none()
        {
            let reason = "has setup time and needs standard_lot_qty";
            self.add_source(CostFaultCode::MissingStandardLot, source, reason);
        }
    }

    fn component(&mut self, parent: &NodeKey, line: &BomComponentLine) {
        let place = self.place(parent);
        let (component, component_name) =
            number_and_name(&self.input.names.items, &line.component_item_id);
        let message = format!(
            "BOM line {} of item {} at site {} needs a positive quantity of component {component} in a unit of its unit family.",
            line.durable_key, place.item.item, place.site.site
        );
        self.faults.insert(CostFault {
            component: Some(ComponentRef {
                component,
                component_name,
                component_item_id: line.component_item_id.clone(),
                bom_operation_line_id: line.bom_operation_line_id.clone(),
            }),
            ..at(CostFaultCode::InvalidComponent, place, message)
        });
    }

    fn operation(&mut self, operation: &RawOperation, site: &SiteRef) {
        let center = work_center(&self.input.names, &operation.work_center_id);
        let mut add = |code, reason: &str| {
            let message = format!(
                "Operation {} at work center {} needs {reason}.",
                operation.number, center.work_center
            );
            self.faults.insert(CostFault {
                site: Some(site.clone()),
                work_center: Some(center.clone()),
                operation: Some(reference(operation)),
                ..CostFault::new(code, message)
            });
        };
        if positive(operation.run_rate).is_none() {
            add(
                CostFaultCode::MissingRunRate,
                "a run_rate above 0 and below 1000000000000",
            );
        }
        if nonnegative(operation.setup_s).is_none() {
            add(
                CostFaultCode::InvalidSetupTime,
                "a setup_time of 0 or more and below 1000000000000",
            );
        }
    }

    fn cycle(&mut self, path: &[NodeKey]) {
        let cycle: Vec<_> = path.iter().map(|node| self.place(node)).collect();
        let names: Vec<_> = cycle
            .iter()
            .map(|n| format!("{} at site {}", n.item.item, n.site.site))
            .collect();
        let message = format!(
            "These items need each other: {}. Each one needs the next, and the last one needs the first.",
            names.join(", ")
        );
        self.faults.insert(CostFault {
            cycle,
            ..CostFault::new(CostFaultCode::Cycle, message)
        });
    }
}

fn reference(operation: &RawOperation) -> OperationRef {
    OperationRef {
        operation: operation.number.clone(),
        bom_operation_id: operation.id.clone(),
    }
}

/// The reason why one source has no cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The checks have reported a missing or invalid input.
    Missing,
    OutOfRange,
}

impl From<PlanError> for Stop {
    fn from(error: PlanError) -> Self {
        if error.is_arithmetic_overflow() {
            Self::OutOfRange
        } else {
            Self::Missing
        }
    }
}

fn range(value: Option<Decimal>) -> Result<Decimal, Stop> {
    value.ok_or(Stop::OutOfRange)
}

fn storable(cost: Cost) -> Result<Cost, Stop> {
    let stored = cost.rounded();
    let fits = [stored.material, stored.labor, stored.overhead]
        .iter()
        .all(|n| *n < COST_LIMIT);
    if fits {
        Ok(cost)
    } else {
        Err(Stop::OutOfRange)
    }
}

/// Costs of the items below the current one.
struct Calculation<'a> {
    input: &'a CostInput,
    routes: &'a Routes<'a>,
    standard: BTreeMap<NodeKey, Cost>,
}

impl Calculation<'_> {
    fn source(&self, item: &NodeKey, source: &ItemSource) -> Result<SourceCost, Stop> {
        let (cost, parts, operations) = match source.source_type {
            SourceType::Buy => {
                let cost = Cost {
                    material: nonnegative(self.input.price(source)).ok_or(Stop::Missing)?,
                    ..Cost::default()
                };
                (cost, Vec::new(), Vec::new())
            }
            SourceType::Transfer => {
                let origin = source.src_site_location_id.as_ref();
                let origin = node(&source.item_id, origin.ok_or(Stop::Missing)?);
                let cost = self.standard.get(&origin).ok_or(Stop::Missing)?;
                (*cost, Vec::new(), Vec::new())
            }
            SourceType::Make => {
                let mut parts = Vec::new();
                let one = RequirementBasis::from(Decimal::ONE);
                self.parts(source, one, one, &mut Vec::new(), &mut parts)?;
                let operations = if self.routes.is_phantom(item) {
                    Vec::new()
                } else {
                    self.operations(source)?
                };
                let cost = good_unit(&parts, &operations, source.item_yield())?;
                (cost, parts, operations)
            }
        };
        Ok(SourceCost {
            cost: storable(cost)?,
            parts,
            operations,
        })
    }

    // Replace each phantom with its own parts. Multiply along the path and
    // divide once for each part, as MRP does.
    fn parts(
        &self,
        source: &ItemSource,
        gross: RequirementBasis,
        net: RequirementBasis,
        path: &mut Vec<String>,
        found: &mut Vec<PartUse>,
    ) -> Result<(), Stop> {
        let revision = self.routes.revision(source).ok_or(Stop::Missing)?;
        let stock_rate = source.parent_stock_rate.ok_or(Stop::Missing)?;
        for line in &revision.components {
            let extend = |basis, component_yield_pct| {
                component_basis(
                    basis,
                    line.quantity_per_unit,
                    line.comp_rate,
                    stock_rate,
                    component_yield_pct,
                )
            };
            let pct = source.input_pct(line.operation_index);
            let gross = extend(gross.at_step(pct)?, line.component_yield_pct)?;
            let net = extend(net.at_step(pct)?, Decimal::ONE_HUNDRED)?;
            let child = node(&line.component_item_id, &source.site_location_id);
            path.push(line.durable_key.clone());
            if self.routes.is_phantom(&child) {
                let phantom = self.routes.preferred(&child).ok_or(Stop::Missing)?;
                self.parts(phantom, gross, net, path, found)?;
            } else {
                found.push(PartUse {
                    path: path.clone(),
                    bom_operation_line_id: line.bom_operation_line_id.clone(),
                    component_item_id: line.component_item_id.clone(),
                    quantity: gross.ratio()?,
                    net_quantity: net.ratio()?,
                    cost: *self.standard.get(&child).ok_or(Stop::Missing)?,
                });
            }
            path.pop();
        }
        Ok(())
    }

    fn operations(&self, source: &ItemSource) -> Result<Vec<OperationCost>, Stop> {
        let revision = self.routes.revision(source).ok_or(Stop::Missing)?;
        let operations = self.input.operations.get(&revision.id);
        let operations = operations.filter(|o| !o.is_empty()).ok_or(Stop::Missing)?;
        let lot = positive(self.input.standard_lots.get(&source.id).copied());
        let costed = |(index, operation): (usize, &RawOperation)| {
            let input_rate = source.input_pct(index) / Decimal::ONE_HUNDRED;
            let setup_s = nonnegative(operation.setup_s)?;
            if setup_s > Decimal::ZERO {
                lot?;
            }
            let rate = self.input.rates.get(&operation.work_center_id)?;
            Some(OperationCost {
                input_rate,
                bom_operation_id: operation.id.clone(),
                work_center_id: operation.work_center_id.clone(),
                setup_s,
                run_rate: positive(operation.run_rate)?,
                standard_lot_qty: lot,
                labor_rate: nonnegative(rate.labor)?,
                overhead_rate: nonnegative(rate.overhead)?,
            })
        };
        operations
            .iter()
            .enumerate()
            .map(|operation| costed(operation).ok_or(Stop::Missing))
            .collect()
    }
}

/// Adds parts and time for one started unit and divides by the yield last.
fn good_unit(
    parts: &[PartUse],
    operations: &[OperationCost],
    yield_pct: Decimal,
) -> Result<Cost, Stop> {
    if yield_pct <= Decimal::ZERO {
        return Err(Stop::Missing);
    }
    let good = |started: Decimal| {
        range(
            started
                .checked_mul(Decimal::ONE_HUNDRED)
                .and_then(|n| n.checked_div(yield_pct))
                .map(|n| n.normalize()),
        )
    };
    let used = |value: fn(&Cost) -> Decimal| {
        let mut sum = Some(Decimal::ZERO);
        for part in parts {
            sum = sum
                .zip(part.quantity.checked_mul(value(&part.cost)))
                .and_then(|(sum, cost)| sum.checked_add(cost));
        }
        range(sum)
    };
    let time = |rate: fn(&OperationCost) -> Decimal| range(hourly(operations, rate));
    let add = |a: Decimal, b: Decimal| range(a.checked_add(b));
    Ok(Cost {
        material: good(used(|c| c.material)?)?,
        labor: good(add(used(|c| c.labor)?, time(|o| o.labor_rate)?)?)?,
        overhead: good(add(used(|c| c.overhead)?, time(|o| o.overhead_rate)?)?)?,
    })
}

// Setup is in seconds and rates are for one hour. Divide by 3600 after all products.
fn hourly(operations: &[OperationCost], rate: fn(&OperationCost) -> Decimal) -> Option<Decimal> {
    let mut setup = Decimal::ZERO;
    let mut run = Decimal::ZERO;
    let mut lot = None;
    for operation in operations {
        let rate = rate(operation);
        setup = setup.checked_add(operation.setup_s.checked_mul(rate)?)?;
        run = run.checked_add(
            rate.checked_mul(operation.input_rate)?
                .checked_div(operation.run_rate)?,
        )?;
        lot = operation.standard_lot_qty;
    }
    // Without a lot there is no setup, because the checks require one.
    match lot {
        Some(lot) => setup
            .checked_div(lot.checked_mul(SECONDS_PER_HOUR)?)?
            .checked_add(run),
        None => Some(run),
    }
}
