//! Material balances before MRP assigns free units.
use super::PlanState;
use crate::{Pegging, PlanError, PlanningSnapshot, PoolNodeKey, Requirement, SupplyRef};
use chrono::NaiveDate;
use rust_decimal::Decimal;

/// Usable supply after reservations.
#[derive(Debug)]
pub struct Supply {
    /// Stock or real order.
    pub source: SupplyRef,
    /// Only a scheduled finish can date this supply.
    pub uncertain: bool,
    /// Business number.
    pub name: String,
    /// Free base units.
    pub quantity: Decimal,
    /// Expected date after goods processing, absent for stock.
    pub ready: Option<NaiveDate>,
    /// Last usable date of a lot.
    pub last: Option<NaiveDate>,
}
/// One item, site and demand pool.
#[derive(Debug)]
pub struct Pool {
    /// Pool identity.
    pub node: PoolNodeKey,
    /// Free units.
    pub supplies: Vec<Supply>,
    /// Open needs with the units left after hard allocations.
    pub needs: Vec<(Requirement, Decimal)>,
    /// Allocations to resolve separately.
    pub hard: Vec<Pegging>,
}

/// Reads the same balances as netting before it creates any orders.
///
/// # Errors
/// Returns the validation and quantity errors of MRP.
pub fn pools(snapshot: &PlanningSnapshot) -> Result<Vec<Pool>, PlanError> {
    let calendars = crate::schedule::CalendarIndex::new(snapshot)?;
    crate::validate::validate_occurrences(snapshot, &calendars)?;
    let graph = crate::graph::build_for(snapshot, |p| p.phantom && !p.requires_engineering_def)?;
    let catalog = super::Catalog::new(snapshot);
    let mut plan = PlanState::new(snapshot, &graph, &calendars)?;

    let mut result = Vec::new();
    for node in &graph.order {
        let Some(pools) = plan.pending.remove(node) else {
            continue;
        };
        let pair = (&node.item_id, &node.site_location_id);
        for (id, mut pool) in pools {
            let key = PoolNodeKey {
                item_id: node.item_id.clone(),
                site_location_id: node.site_location_id.clone(),
                demand_pool_id: id,
            };
            plan.keys.clear();
            plan.rows.next_requirement = crate::ReqId(1);
            if let Some(policy) = catalog.policies.get(&pair)
                && policy.phantom
                && !policy.requires_engineering_def
            {
                let requirements = plan.prepare_pool(&mut pool, policy, &key.demand_pool_id)?;
                let sources = catalog
                    .sources
                    .get(&pair)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                super::phantom::expand(&mut plan, &pool, requirements, &catalog, |day| {
                    super::phantom_source(sources, day, snapshot, node)
                })?;
                plan.result.requirements.clear();
                continue;
            }
            for row in std::mem::take(&mut pool.demands) {
                pool.open_qty
                    .insert(plan.rows.next_requirement, row.quantity);
                plan.add_requirement(row, key.clone());
            }
            super::hard::pre_match(
                &mut pool,
                &plan.result.requirements,
                &mut plan.result.peggings,
                &mut plan.result.actions,
            )?;
            let needs = plan
                .result
                .requirements
                .drain(..)
                .map(|row| {
                    let open = pool.open_qty[&row.id];
                    (row, open)
                })
                .collect();
            let supplies = pool
                .supplies
                .into_iter()
                .filter(|(_, v)| {
                    (!v.uncertain || v.receipt.is_some()) && v.remaining_qty > Decimal::ZERO
                })
                .map(|(source, v)| {
                    Ok(Supply {
                        uncertain: v.uncertain,
                        source,
                        name: v.durable_key.to_owned(),
                        quantity: v.remaining_qty,
                        ready: match v.receipt {
                            Some(r) => crate::propagate::earliest_receipt(
                                r,
                                snapshot.snapshot_date,
                                &calendars,
                            )?,
                            None => v.expected_date(),
                        },
                        last: v.last_usable_date,
                    })
                })
                .collect::<Result<_, PlanError>>()?;
            result.push(Pool {
                node: key,
                supplies,
                needs,
                hard: std::mem::take(&mut plan.result.peggings),
            });
        }
    }
    Ok(result)
}
