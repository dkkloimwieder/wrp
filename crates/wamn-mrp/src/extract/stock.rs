//! Opening stock and undated inventory reservations (section 4.2, item 2).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use mrp_core::{BlockedInventory, ExtKey, OpeningStock, PoolNodeKey, qty};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Extracted, key};
use crate::{Error, base_quantity, error};

#[derive(sqlx::FromRow)]
struct Inventory {
    id: String,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    quantity: Decimal,
    conversion_rate: Decimal,
    compatible_uom: bool,
    nettable: bool,
    reserved: Decimal,
}

pub(super) async fn load(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
    data: &mut Extracted,
) -> Result<(), Error> {
    // Sum locks before joining so each inventory balance is counted once.
    let rows = sqlx::query_as::<_, Inventory>(concat!(
        "WITH active_lines AS (",
        include_str!("active_allocation_lines.sql"),
        r#"), reservations AS (
             SELECT supply_inventory_id, sum(open_qty) AS reserved,
                    bool_and(compatible_uom) AS compatible_uom
             FROM active_lines
             WHERE supply_inventory_id IS NOT NULL
             GROUP BY supply_inventory_id
         )
         SELECT i.id, i.item_id, l.site_location_id, i.demand_pool_id,
                i.quantity, u.conversion_rate,
                u.uom_type_id = item.uom_type_id AND coalesce(r.compatible_uom, true) AS compatible_uom,
                s.active AND t.nettable AS nettable, coalesce(r.reserved, 0) AS reserved
         FROM inventory i
         JOIN inventory_status s ON s.id = i.status_id
         JOIN location l ON l.id = i.location_id
         JOIN location_type t ON t.id = l.type_id
         JOIN item ON item.id = i.item_id
         JOIN unit_of_measure u ON u.id = i.uom_id
         LEFT JOIN reservations r ON r.supply_inventory_id = i.id
         WHERE NOT i.composite
           AND ((s.active AND t.nettable AND i.quantity > 0) OR r.supply_inventory_id IS NOT NULL)
         ORDER BY i.id COLLATE "C"
        "#
    ))
    .bind(snapshot_at)
    .fetch_all(db)
    .await?;

    let mut opening = BTreeMap::new();
    for row in rows {
        if !row.compatible_uom {
            return Err(error::wrong_uom());
        }
        let quantity = base_quantity(row.quantity, row.conversion_rate)?;
        let reserved = row.reserved.min(quantity);
        if row.reserved > quantity {
            data.warnings.push(format!(
                "Inventory {} reservations clamped from {} to {} base units",
                row.id,
                row.reserved.normalize(),
                quantity.normalize()
            ));
        }
        if quantity.is_zero() {
            continue;
        }

        let node = PoolNodeKey {
            item_id: key(row.item_id),
            site_location_id: key(row.site_location_id),
            demand_pool_id: key(row.demand_pool_id),
        };
        if !row.nettable {
            // Only locked identities reach this branch. The query's byte
            // order matches ExtKey ordering for blocked stock and warnings.
            data.snapshot.blocked_inventory.push(BlockedInventory {
                inventory_id: ExtKey(row.id),
                node,
                quantity: reserved,
            });
            continue;
        }

        let stock = opening.entry(node).or_insert_with_key(|node| OpeningStock {
            node: node.clone(),
            free_qty: Decimal::ZERO,
            hard_inventory: BTreeMap::new(),
        });
        let free = qty::checked_sub(quantity, reserved).map_err(|_| error::quantity())?;
        stock.free_qty = qty::checked_add(stock.free_qty, free).map_err(|_| error::quantity())?;
        if reserved > Decimal::ZERO {
            stock.hard_inventory.insert(ExtKey(row.id), reserved);
        }
    }
    data.snapshot.opening_stock = opening.into_values().collect();
    Ok(())
}
