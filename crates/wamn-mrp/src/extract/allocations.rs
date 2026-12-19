//! Resolve active locks against open occurrences (section 4.2, item 4).
//!
//! Valid demand beyond the calculation horizon still reserves supply. Its
//! inventory stays hard or blocked, and its inbound quantities are deducted
//! from the matched receipts. Neither that demand nor a hard allocation for
//! it enters the snapshot. Missing or invalid endpoints instead drop the lock
//! with a warning.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::{DateTime, Utc};
use mrp_core::{
    DemandOccurrence, DemandRef, ExtKey, HardAllocation, PoolNodeKey, SupplyKind, SupplyRef, qty,
};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Extracted, key, node, orders::Releases, stock::Identity};
use crate::{Error, error};

#[derive(sqlx::FromRow)]
struct Line {
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    open_qty: Decimal,
    compatible_uom: bool,
    supply_inventory_id: Option<String>,
    supply_purchase_order_line_id: Option<Uuid>,
    supply_purchase_order_line_release_id: Option<Uuid>,
    supply_work_order_id: Option<Uuid>,
    supply_transfer_order_line_id: Option<Uuid>,
    demand_sales_order_line_id: Option<Uuid>,
    demand_sales_order_line_release_id: Option<Uuid>,
    demand_work_order_operation_line_id: Option<Uuid>,
    demand_transfer_order_line_id: Option<Uuid>,
}

fn external(kind: SupplyKind, id: Uuid) -> SupplyRef {
    SupplyRef::External { kind, id: key(id) }
}

impl Line {
    fn supply(&self) -> Result<SupplyRef, Error> {
        if let Some(id) = &self.supply_inventory_id {
            Ok(SupplyRef::HardInventory {
                inventory_id: ExtKey(id.clone()),
            })
        } else if let Some(id) = self.supply_purchase_order_line_release_id {
            Ok(external(SupplyKind::PurchaseOrderLineRelease, id))
        } else if let Some(id) = self.supply_purchase_order_line_id {
            Ok(external(SupplyKind::PurchaseOrderLine, id))
        } else if let Some(id) = self.supply_work_order_id {
            Ok(external(SupplyKind::WorkOrder, id))
        } else if let Some(id) = self.supply_transfer_order_line_id {
            Ok(external(SupplyKind::TransferInTransit, id))
        } else {
            Err(error::unknown("allocation supply", self.id))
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
            Err(error::unknown("allocation demand", self.id))
        }
    }
}

fn subtract(left: Decimal, right: Decimal) -> Result<Decimal, Error> {
    qty::checked_sub(left, right).map_err(|_| error::quantity())
}

// Parent queues point at the same balances as explicit release references.
// Only the queue heads advance, so each exhausted occurrence is skipped once.
struct Book<K> {
    balances: BTreeMap<K, (PoolNodeKey, Decimal)>,
    queues: BTreeMap<K, VecDeque<K>>,
}

impl<K: Ord + Clone> Book<K> {
    fn new() -> Self {
        Self {
            balances: BTreeMap::new(),
            queues: BTreeMap::new(),
        }
    }

    fn insert(&mut self, id: K, node: &PoolNodeKey, quantity: Decimal) {
        if quantity > Decimal::ZERO {
            self.balances.insert(id, (node.clone(), quantity));
        }
    }

    fn schedule(&mut self, parent: K, ids: impl Iterator<Item = K>) {
        // The residual line or either leg of a transfer may have no balance.
        let parts = ids.filter(|id| self.balances.contains_key(id)).collect();
        self.queues.insert(parent, parts);
    }

    fn node(&self, target: &K) -> Option<&PoolNodeKey> {
        let id = match self.queues.get(target) {
            Some(queue) => queue.front()?,
            None => target,
        };
        self.balances.get(id).map(|(node, _)| node)
    }

    fn head(&mut self, target: &K) -> Option<(K, Decimal)> {
        if let Some(queue) = self.queues.get_mut(target) {
            while let Some(id) = queue.front() {
                let qty = self.balances[id].1;
                if qty > Decimal::ZERO {
                    return Some((id.clone(), qty));
                }
                queue.pop_front();
            }
            None
        } else {
            let qty = self.balances.get(target)?.1;
            (qty > Decimal::ZERO).then(|| (target.clone(), qty))
        }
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
struct Reservations {
    future_demands: BTreeSet<DemandRef>,
    inventory: BTreeMap<ExtKey, Decimal>,
    future_receipts: BTreeMap<SupplyRef, Decimal>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
    inventory: &[Identity],
    releases: Releases,
    future_demands: Vec<DemandOccurrence>,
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
    if rows.is_empty() {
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
                kind: row.kind,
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
        reservations.future_demands.insert(row.demand);
    }
    for (id, releases) in releases.purchases {
        let parent = external(SupplyKind::PurchaseOrderLine, id);
        supplies.schedule(
            parent.clone(),
            releases
                .into_iter()
                .map(|r| external(SupplyKind::PurchaseOrderLineRelease, r))
                .chain([parent]),
        );
    }
    for (id, releases) in releases.sales {
        let parent = DemandRef::SalesOrderLine(key(id));
        demands.schedule(
            parent.clone(),
            releases
                .into_iter()
                .map(|r| DemandRef::SalesOrderLineRelease(key(r)))
                .chain([parent]),
        );
    }
    for row in &rows {
        if let Some(id) = row.supply_transfer_order_line_id {
            let transit = external(SupplyKind::TransferInTransit, id);
            let awaiting = external(SupplyKind::TransferAwaitingDispatch, id);
            supplies.schedule(transit.clone(), [transit, awaiting].into_iter());
        }
    }

    // Reject missing or mismatched endpoints before they can take any capacity.
    let mut claims = Vec::new();
    for row in rows {
        if !row.compatible_uom {
            return Err(error::wrong_uom());
        }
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
            data.warnings
                .push(format!("Allocation {} dropped due to {reason}", row.id));
            continue;
        }
        claims.push(Claim {
            id: row.id,
            supply,
            demand,
            requested: row.open_qty,
        });
    }

    // SQL orders named locks first. Pair each one before the next claim
    // sees its balances, so an unmatched tail never consumes capacity.
    for claim in claims {
        pair(claim, &mut supplies, &mut demands, &mut reservations, data)?;
    }
    for row in &mut data.snapshot.supplies {
        let id = SupplyRef::External {
            kind: row.kind,
            id: row.id.clone(),
        };
        if let Some(&reserved) = reservations.future_receipts.get(&id) {
            row.remaining_qty = subtract(row.remaining_qty, reserved)?;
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
    reservations: &mut Reservations,
    data: &mut Extracted,
) -> Result<(), Error> {
    let mut left = claim.requested;
    // Each step exhausts a queue head or finishes the lock.
    while left > Decimal::ZERO {
        let Some((supply, available)) = supplies.head(&claim.supply) else {
            break;
        };
        let Some((demand, needed)) = demands.head(&claim.demand) else {
            break;
        };
        let open_qty = left.min(available).min(needed);
        supplies.debit(&supply, open_qty)?;
        demands.debit(&demand, open_qty)?;
        let future = reservations.future_demands.contains(&demand);
        if let SupplyRef::HardInventory { inventory_id } = &supply {
            let total = reservations
                .inventory
                .entry(inventory_id.clone())
                .or_default();
            *total = qty::checked_add(*total, open_qty).map_err(|_| error::quantity())?;
        } else if future {
            let total = reservations
                .future_receipts
                .entry(supply.clone())
                .or_default();
            *total = qty::checked_add(*total, open_qty).map_err(|_| error::quantity())?;
        }
        if !future {
            data.snapshot.hard_allocations.push(HardAllocation {
                allocation_line_id: key(claim.id),
                supply,
                demand,
                open_qty,
            });
        }
        left = subtract(left, open_qty)?;
    }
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
