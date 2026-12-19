//! Opening stock and undated inventory reservations (section 4.2, item 2).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use mrp_core::{BlockedInventory, ExtKey, OpeningStock, PlanningSnapshot, PoolNodeKey, qty};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::node;
use crate::{Error, base_quantity, error};

#[derive(sqlx::FromRow)]
struct Inventory {
    id: String,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    quantity: Decimal,
    conversion_rate: Option<Decimal>,
    nettable: bool,
}

pub(super) struct Identity {
    pub id: ExtKey,
    pub node: PoolNodeKey,
    pub quantity: Decimal,
    nettable: bool,
}

pub(super) async fn load(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
) -> Result<Vec<Identity>, Error> {
    let rows = sqlx::query_as::<_, Inventory>(concat!(
        "WITH active_lines AS (",
        include_str!("active_allocation_lines.sql"),
        r#")
         SELECT i.id, i.item_id, l.site_location_id, i.demand_pool_id,
                i.quantity, u.conversion_rate, s.active AND t.nettable AS nettable
         FROM inventory i
         JOIN inventory_status s ON s.id = i.status_id
         JOIN location l ON l.id = i.location_id
         JOIN location_type t ON t.id = l.type_id
         JOIN item ON item.id = i.item_id
         LEFT JOIN unit_of_measure u ON u.id = i.uom_id AND u.uom_type_id = item.uom_type_id
         WHERE NOT i.composite AND i.quantity > 0
           AND ((s.active AND t.nettable) OR EXISTS (
               SELECT 1 FROM active_lines a WHERE a.supply_inventory_id = i.id
           ))
         ORDER BY i.id COLLATE "C"
        "#
    ))
    .bind(snapshot_at)
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(Identity {
                id: ExtKey(row.id),
                node: node(row.item_id, row.site_location_id, row.demand_pool_id),
                quantity: base_quantity(
                    row.quantity,
                    row.conversion_rate.ok_or_else(error::wrong_uom)?,
                )?,
                nettable: row.nettable,
            })
        })
        .collect()
}

// Both visible and future demand reserve stock. Unpaired units remain free
// if nettable, or outside the snapshot if blocked.
pub(super) fn aggregate(
    rows: Vec<Identity>,
    reservations: &BTreeMap<ExtKey, Decimal>,
    snapshot: &mut PlanningSnapshot,
) -> Result<(), Error> {
    let mut opening = BTreeMap::new();
    for row in rows {
        let reserved = reservations.get(&row.id).copied().unwrap_or_default();
        if !row.nettable {
            if reserved > Decimal::ZERO {
                snapshot.blocked_inventory.push(BlockedInventory {
                    inventory_id: row.id,
                    node: row.node,
                    quantity: reserved,
                });
            }
            continue;
        }
        let stock = opening
            .entry(row.node)
            .or_insert_with_key(|node| OpeningStock {
                node: node.clone(),
                free_qty: Decimal::ZERO,
                hard_inventory: BTreeMap::new(),
            });
        let free = qty::checked_sub(row.quantity, reserved).map_err(|_| error::quantity())?;
        stock.free_qty = qty::checked_add(stock.free_qty, free).map_err(|_| error::quantity())?;
        if reserved > Decimal::ZERO {
            stock.hard_inventory.insert(row.id, reserved);
        }
    }
    snapshot.opening_stock = opening.into_values().collect();
    Ok(())
}
