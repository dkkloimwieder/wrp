//! Resolve active locks against open occurrences (section 4.2, item 4).
//!
//! Protect explicit release requests independently on the supply and demand
//! sides before pairing any claims. Each release serves its explicit claims
//! in order of `created_at` and the durable `allocation_line.number`.
//! Generic endpoints draw only the unprotected balance, FIFO across releases
//! and then the line residual. Transfers use transit before awaiting dispatch.
//!
//! Pair each claim once, debiting only matched units. When one side is short,
//! any unused protection becomes available at the original FIFO position,
//! subject to the remaining explicit requests for that release.
//!
//! Follow matched reservations from current demand through work orders and
//! transfers awaiting dispatch within scope. At each retained future need,
//! include the inputs of free production and transfer receipts due in time.
//! A transfer from another subsidiary ends a scoped walk.
//! Other demand beyond the calculation horizon still reserves supply. Its
//! inventory stays hard or blocked, and its inbound quantities are deducted
//! from the matched receipts. Future sales may still consume forecasts, but
//! their locks stay out of the plan. Missing or invalid endpoints drop the lock
//! with a warning.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use mrp_core::{
    DemandOccurrence, DemandRef, EnabledSupply, ExtKey, HardAllocation, PlanningSnapshot,
    PoolNodeKey, SupplyRef, SupplyType, qty,
};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Extracted, key, node, orders::Releases, stock::Identity};
use crate::{Error, Reservation, error};

#[derive(sqlx::FromRow)]
struct Line {
    #[sqlx(flatten)]
    lock: Reservation,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    supply_inventory_id: Option<String>,
    supply_purchase_order_line_id: Option<Uuid>,
    supply_work_order_id: Option<Uuid>,
    supply_transfer_order_line_id: Option<Uuid>,
    demand_sales_order_line_id: Option<Uuid>,
    demand_sales_order_line_release_id: Option<Uuid>,
    demand_work_order_operation_line_id: Option<Uuid>,
    demand_transfer_order_line_id: Option<Uuid>,
}

fn external(supply_type: SupplyType, id: Uuid) -> SupplyRef {
    SupplyRef::External {
        supply_type,
        id: key(id),
    }
}

impl Line {
    fn supply(&self) -> Result<SupplyRef, Error> {
        if let Some(id) = &self.supply_inventory_id {
            Ok(SupplyRef::HardInventory {
                inventory_id: ExtKey(id.clone()),
            })
        } else if let Some(id) = self.lock.supply_purchase_order_line_release_id {
            Ok(external(SupplyType::PurchaseOrderLineRelease, id))
        } else if let Some(id) = self.supply_purchase_order_line_id {
            Ok(external(SupplyType::PurchaseOrderLine, id))
        } else if let Some(id) = self.supply_work_order_id {
            Ok(external(SupplyType::WorkOrder, id))
        } else if let Some(id) = self.supply_transfer_order_line_id {
            Ok(external(SupplyType::TransferInTransit, id))
        } else {
            Err(error::unknown("allocation supply", self.lock.id))
        }
    }

    fn demand(&self) -> Result<DemandRef, Error> {
        if let Some(id) = self.demand_sales_order_line_release_id {
            Ok(DemandRef::SalesOrderLineRelease(key(id)))
        } else if let Some(id) = self.demand_sales_order_line_id {
            Ok(DemandRef::SalesOrderLine(key(id)))
        } else if let Some(id) = self.demand_work_order_operation_line_id {
            Ok(DemandRef::WorkOrderOperationLine(key(id)))
        } else if let Some(id) = self.demand_transfer_order_line_id {
            Ok(DemandRef::TransferOrderLine(key(id)))
        } else {
            Err(error::unknown("allocation demand", self.lock.id))
        }
    }
}

fn subtract(left: Decimal, right: Decimal) -> Result<Decimal, Error> {
    qty::checked_sub(left, right).map_err(|_| error::quantity())
}

struct Release<K> {
    parent: K,
    position: usize,
    pending: Decimal,
}

struct Book<K> {
    balances: BTreeMap<K, (PoolNodeKey, Decimal)>,
    // Index by schedule position so a skipped release can rejoin the FIFO.
    queues: BTreeMap<K, BTreeMap<usize, K>>,
    releases: BTreeMap<K, Release<K>>,
}

impl<K: Ord + Clone> Book<K> {
    fn new() -> Self {
        Self {
            balances: BTreeMap::new(),
            queues: BTreeMap::new(),
            releases: BTreeMap::new(),
        }
    }

    fn insert(&mut self, id: K, node: &PoolNodeKey, quantity: Decimal) {
        if quantity > Decimal::ZERO {
            self.balances.insert(id, (node.clone(), quantity));
        }
    }

    fn schedule(&mut self, parent: K, ids: impl Iterator<Item = K>) {
        // Keep individual balances. A blanket's total need not fit a Decimal.
        let mut parts = BTreeMap::new();
        for (position, id) in ids.enumerate() {
            if !self.balances.contains_key(&id) {
                continue;
            }
            if id != parent {
                self.releases.insert(
                    id.clone(),
                    Release {
                        parent: parent.clone(),
                        position,
                        pending: Decimal::ZERO,
                    },
                );
            }
            parts.insert(position, id);
        }
        self.queues.insert(parent, parts);
    }

    fn node(&self, target: &K) -> Option<&PoolNodeKey> {
        let id = match self.queues.get(target) {
            Some(queue) => queue.first_key_value()?.1,
            None => target,
        };
        self.balances.get(id).map(|(node, _)| node)
    }

    fn protect(&mut self, target: &K, requested: Decimal) -> Result<(), Error> {
        if let Some(release) = self.releases.get_mut(target) {
            release.pending =
                qty::checked_add(release.pending, requested).map_err(|_| error::quantity())?;
        }
        Ok(())
    }

    fn finish(&mut self, target: &K, requested: Decimal) -> Result<(), Error> {
        if let Some(release) = self.releases.get_mut(target) {
            release.pending = subtract(release.pending, requested)?;
            if self.balances[target].1 > release.pending {
                let Some(queue) = self.queues.get_mut(&release.parent) else {
                    unreachable!("a release must have a parent schedule")
                };
                queue
                    .entry(release.position)
                    .or_insert_with(|| target.clone());
            }
        }
        Ok(())
    }

    fn head(&mut self, target: &K) -> Result<Option<(K, Decimal)>, Error> {
        let Some(queue) = self.queues.get_mut(target) else {
            // Explicit claims compete in precedence order for the full balance.
            let qty = self.balances[target].1;
            return Ok((qty > Decimal::ZERO).then(|| (target.clone(), qty)));
        };
        while let Some(entry) = queue.first_entry() {
            let id = entry.get();
            let mut free = self.balances[id].1;
            if let Some(release) = self.releases.get(id) {
                free = subtract(free, release.pending)?;
            }
            if free > Decimal::ZERO {
                return Ok(Some((id.clone(), free)));
            }
            entry.remove();
        }
        Ok(None)
    }

    fn debit(&mut self, id: &K, quantity: Decimal) -> Result<(), Error> {
        let Some((_, balance)) = self.balances.get_mut(id) else {
            unreachable!("only resolved occurrences can be debited")
        };
        *balance = subtract(*balance, quantity)?;
        Ok(())
    }
}

struct Claim {
    id: Uuid,
    supply: SupplyRef,
    demand: DemandRef,
    requested: Decimal,
}

#[derive(Default)]
struct Reservations<'a> {
    future_demands: BTreeMap<&'a DemandRef, Option<&'a EnabledSupply>>,
    inventory: BTreeMap<ExtKey, Decimal>,
    future_locks: Vec<HardAllocation>,
}

impl Reservations<'_> {
    fn required_orders(
        &self,
        snapshot: &PlanningSnapshot,
        future: &[DemandOccurrence],
        inputs: &[super::work_orders::Input],
        supplies: &Book<SupplyRef>,
        demands: &Book<DemandRef>,
    ) -> BTreeSet<EnabledSupply> {
        // A long combined job can finish after the horizon even when all its
        // inputs are already in the snapshot. Never certify an omitted input.
        let groups: BTreeSet<_> = snapshot
            .policies
            .iter()
            .filter(|p| p.combines_needs())
            .map(|p| (&p.item_id, &p.site_location_id))
            .collect();
        let missing: BTreeSet<_> = future
            .iter()
            .filter_map(|d| d.enables_supply.clone())
            .chain(
                inputs
                    .iter()
                    .map(|i| EnabledSupply::WorkOrder(key(i.work_order_id))),
            )
            .collect();
        let mut required = BTreeSet::new();
        let sites = snapshot.scope_subsidiary_id.as_ref().map(|scope| {
            snapshot
                .sites
                .iter()
                .filter(|site| &site.subsidiary_id == scope)
                .map(|site| &site.site_location_id)
                .collect::<BTreeSet<_>>()
        });
        let local = |site: &ExtKey| sites.as_ref().is_none_or(|sites| sites.contains(site));
        // A job can have no outstanding inputs. A transfer still awaiting
        // dispatch needs an origin requirement, including a frozen transfer.
        let dispatches: BTreeSet<_> = snapshot
            .demands
            .iter()
            .chain(future)
            .filter_map(|d| Some((d.enables_supply.as_ref()?, &d.node.site_location_id)))
            .collect();
        let mut orders = BTreeMap::new();
        let mut candidates = BTreeMap::<_, Vec<_>>::new();
        let mut pending = Vec::new();
        for row in &snapshot.supplies {
            let Some(order) = row.dependent_order() else {
                continue;
            };
            // Both ends of a transfer must be in scope.
            if !local(&row.node.site_location_id)
                || row
                    .src_site_location_id
                    .as_ref()
                    .is_some_and(|src| !local(src) || !dispatches.contains(&(&order, src)))
            {
                continue;
            }
            let id = SupplyRef::External {
                supply_type: row.supply_type,
                id: row.id.clone(),
            };
            if let Some(date) = row.available_date
                && date > snapshot.calc_horizon_date
                && row
                    .fixed_receipt_date
                    .is_some_and(|d| d >= snapshot.snapshot_date)
                && row.remaining_qty > Decimal::ZERO
            {
                // Follow committed production and transfers like hard matches.
                // Planned descendants can need them after extraction.
                if snapshot.capacity.is_some() {
                    pending.push(order.clone());
                } else if supplies
                    .balances
                    .get(&id)
                    .is_some_and(|(_, free)| *free > Decimal::ZERO)
                {
                    if groups.contains(&(&row.node.item_id, &row.node.site_location_id))
                        && !missing.contains(&order)
                    {
                        required.insert(order.clone());
                    }
                    candidates
                        .entry(row.node.clone())
                        .or_default()
                        .push((date, order.clone()));
                }
            }
            orders.insert(id, order);
        }
        let supplying_order = |lock: &HardAllocation| orders.get(&lock.supply).cloned();
        pending.extend(snapshot.hard_allocations.iter().filter_map(supplying_order));
        if pending.is_empty() {
            return required;
        }
        // A hard match always continues the chain. Only the open part of
        // a retained input can bring additional free receipts into scope.
        let mut upstream = BTreeMap::<_, Vec<_>>::new();
        for lock in &self.future_locks {
            if let Some(order) = self.future_demands[&lock.demand]
                && let Some(supplier) = supplying_order(lock)
            {
                upstream.entry(order).or_default().push(supplier);
            }
        }
        let mut needs = BTreeMap::<_, Vec<_>>::new();
        for row in future {
            if let Some(order) = &row.enables_supply
                && demands
                    .balances
                    .get(&row.demand)
                    .is_some_and(|(_, open)| *open > Decimal::ZERO)
            {
                needs
                    .entry(order.clone())
                    .or_default()
                    .push((row.node.clone(), row.need_date));
            }
        }
        for input in inputs {
            needs
                .entry(EnabledSupply::WorkOrder(key(input.work_order_id)))
                .or_default()
                .push((input.node(), input.need_date));
        }
        // Pop each candidate once, even when a later need extends the date
        // at the same pool. Netting decides the actual quantities and pegs.
        for rows in candidates.values_mut() {
            rows.sort_unstable_by_key(|(date, _)| std::cmp::Reverse(*date));
        }
        while let Some(order) = pending.pop() {
            if let Some(suppliers) = upstream.remove(&order) {
                pending.extend(suppliers);
            }
            if let Some(lines) = needs.remove(&order) {
                for (node, need) in lines {
                    if let Some(rows) = candidates.get_mut(&node) {
                        while let Some((_, supply)) = rows.pop_if(|(date, _)| *date <= need) {
                            pending.push(supply);
                        }
                    }
                }
            }
            required.insert(order);
        }
        required
    }
}

pub(super) async fn load(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
    inventory: &[Identity],
    mut releases: Releases,
    future_demands: &[DemandOccurrence],
    pending_inputs: Vec<super::work_orders::Input>,
    data: &mut Extracted,
) -> Result<BTreeMap<ExtKey, Decimal>, Error> {
    let rows = sqlx::query_as::<_, Line>(concat!(
        include_str!("active_allocation_lines.sql"),
        " ORDER BY (l.supply_purchase_order_line_release_id IS NULL
                    AND l.demand_sales_order_line_release_id IS NULL), l.created_at, l.number COLLATE \"C\""
    ))
    .bind(snapshot_at)
    .fetch_all(db)
    .await?;
    if rows.is_empty()
        && !data.snapshot.supplies.iter().any(|s| {
            s.available_date > Some(data.snapshot.calc_horizon_date)
                && s.dependent_order().is_some()
        })
    {
        return Ok(BTreeMap::new());
    }
    let mut reservations = Reservations::default();
    let mut supplies = Book::new();
    let mut demands = Book::new();
    for row in inventory {
        supplies.insert(
            SupplyRef::HardInventory {
                inventory_id: row.id.clone(),
            },
            &row.node,
            row.quantity,
        );
    }
    for row in &data.snapshot.supplies {
        supplies.insert(
            SupplyRef::External {
                supply_type: row.supply_type,
                id: row.id.clone(),
            },
            &row.node,
            row.remaining_qty,
        );
    }
    for row in &data.snapshot.demands {
        demands.insert(row.demand.clone(), &row.node, row.quantity);
    }
    for row in future_demands {
        demands.insert(row.demand.clone(), &row.node, row.quantity);
        reservations
            .future_demands
            .insert(&row.demand, row.enables_supply.as_ref());
    }
    // Only generic claims need a queue. A named claim can use its release directly.
    for row in &rows {
        if row.lock.supply_purchase_order_line_release_id.is_none()
            && let Some(id) = row.supply_purchase_order_line_id
            && let Some(parts) = releases.purchases.remove(&id)
        {
            let parent = external(SupplyType::PurchaseOrderLine, id);
            supplies.schedule(
                parent.clone(),
                parts
                    .into_iter()
                    .map(|r| external(SupplyType::PurchaseOrderLineRelease, r))
                    .chain([parent]),
            );
        }
        if row.demand_sales_order_line_release_id.is_none()
            && let Some(id) = row.demand_sales_order_line_id
            && let Some(parts) = releases.sales.remove(&id)
        {
            let parent = DemandRef::SalesOrderLine(key(id));
            demands.schedule(
                parent.clone(),
                parts
                    .into_iter()
                    .map(|r| DemandRef::SalesOrderLineRelease(key(r)))
                    .chain([parent]),
            );
        }
        if let Some(id) = row.supply_transfer_order_line_id {
            let transit = external(SupplyType::TransferInTransit, id);
            let awaiting = external(SupplyType::TransferAwaitingDispatch, id);
            supplies.schedule(transit.clone(), [transit, awaiting].into_iter());
        }
    }

    // Reject missing or mismatched endpoints before they can take any capacity.
    let mut claims = Vec::new();
    for row in rows {
        let (requested, _) = row.lock.converted()?;
        let supply = row.supply()?;
        let demand = row.demand()?;
        let expected = node(row.item_id, row.site_location_id, row.demand_pool_id);
        let reason = match (supplies.node(&supply), demands.node(&demand)) {
            (None, _) => Some("missing supply"),
            (_, None) => Some("missing demand"),
            (Some(s), Some(d)) if *s != expected || *d != expected => {
                Some("item, site or pool mismatch")
            }
            _ => None,
        };
        if let Some(reason) = reason {
            data.warnings.push(format!(
                "Allocation {} dropped due to {reason}",
                row.lock.id
            ));
            continue;
        }
        supplies.protect(&supply, requested)?;
        demands.protect(&demand, requested)?;
        claims.push(Claim {
            id: row.lock.id,
            supply,
            demand,
            requested,
        });
    }

    // Every generic side can now use the shared FIFO without taking a named unit.
    for claim in claims {
        pair(claim, &mut supplies, &mut demands, &mut reservations, data)?;
    }
    let required = reservations.required_orders(
        &data.snapshot,
        future_demands,
        &pending_inputs,
        &supplies,
        &demands,
    );
    for input in pending_inputs {
        if required.contains(&EnabledSupply::WorkOrder(key(input.work_order_id))) {
            data.snapshot.demands.push(input.into_demand()?);
        }
    }
    for row in future_demands {
        if row
            .enables_supply
            .as_ref()
            .is_some_and(|order| required.contains(order))
        {
            reservations.future_demands.remove(&row.demand);
            data.snapshot.demands.push(row.clone());
        }
    }
    data.snapshot.retained_orders = required;
    let mut future_receipts = BTreeMap::new();
    for lock in reservations.future_locks {
        if !reservations.future_demands.contains_key(&lock.demand) {
            data.snapshot.hard_allocations.push(lock);
        } else if !matches!(lock.supply, SupplyRef::HardInventory { .. }) {
            let total = future_receipts.entry(lock.supply).or_default();
            *total = qty::checked_add(*total, lock.open_qty).map_err(|_| error::quantity())?;
        }
    }
    for row in &mut data.snapshot.supplies {
        let id = SupplyRef::External {
            supply_type: row.supply_type,
            id: row.id.clone(),
        };
        if let Some(&reserved) = future_receipts.get(&id) {
            row.remaining_qty = subtract(row.remaining_qty, reserved)?;
            row.withheld_qty = reserved;
        }
    }
    // Creation order decides competing claims. Keep the snapshot in line
    // key order, preserving the FIFO walk within each line.
    data.snapshot
        .hard_allocations
        .sort_by(|a, b| a.allocation_line_id.cmp(&b.allocation_line_id));
    Ok(reservations.inventory)
}

fn pair(
    claim: Claim,
    supplies: &mut Book<SupplyRef>,
    demands: &mut Book<DemandRef>,
    reservations: &mut Reservations<'_>,
    data: &mut Extracted,
) -> Result<(), Error> {
    let mut left = claim.requested;
    // Each step exhausts a queue head or finishes the lock.
    while left > Decimal::ZERO {
        let Some((supply, available)) = supplies.head(&claim.supply)? else {
            break;
        };
        let Some((demand, needed)) = demands.head(&claim.demand)? else {
            break;
        };
        let open_qty = left.min(available).min(needed);
        supplies.debit(&supply, open_qty)?;
        demands.debit(&demand, open_qty)?;
        let future = reservations.future_demands.contains_key(&demand);
        if let SupplyRef::HardInventory { inventory_id } = &supply {
            let total = reservations
                .inventory
                .entry(inventory_id.clone())
                .or_default();
            *total = qty::checked_add(*total, open_qty).map_err(|_| error::quantity())?;
        }
        let lock = HardAllocation {
            allocation_line_id: key(claim.id),
            supply,
            demand,
            open_qty,
        };
        if future {
            reservations.future_locks.push(lock);
        } else {
            data.snapshot.hard_allocations.push(lock);
        }
        left = subtract(left, open_qty)?;
    }
    supplies.finish(&claim.supply, claim.requested)?;
    demands.finish(&claim.demand, claim.requested)?;
    let paired = subtract(claim.requested, left)?;
    if paired < claim.requested {
        let source = match &claim.supply {
            SupplyRef::HardInventory { inventory_id } => {
                format!(" on inventory {}", inventory_id.0)
            }
            _ => String::new(),
        };
        data.warnings.push(format!(
            "Allocation {}{source} clamped from {} to {} base units",
            claim.id,
            claim.requested.normalize(),
            paired.normalize(),
        ));
    }
    Ok(())
}
