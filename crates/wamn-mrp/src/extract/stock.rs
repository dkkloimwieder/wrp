//! Opening stock and undated inventory reservations (section 4.2, item 2).

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use mrp_core::{
    BlockedInventory, ExpiringStock, ExtKey, OpeningStock, PlanningSnapshot, PoolNodeKey, qty,
};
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
    lot_id: Option<String>,
    last_usable_date: Option<NaiveDate>,
    nettable: bool,
}

pub(super) struct Identity {
    pub id: ExtKey,
    pub node: PoolNodeKey,
    pub quantity: Decimal,
    lot_id: Option<ExtKey>,
    last_usable_date: Option<NaiveDate>,
    nettable: bool,
}

pub(super) async fn load(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
    timezone: &str,
    snapshot_date: NaiveDate,
) -> Result<Vec<Identity>, Error> {
    let rows = sqlx::query_as::<_, Inventory>(concat!(
        "WITH active_lines AS (",
        include_str!("active_allocation_lines.sql"),
        r#"), lots AS (
         SELECT id, status_id, (expiration_at AT TIME ZONE $2::text)::date AS expiration_date
         FROM lot
        ), stock AS (
         SELECT i.id, i.item_id, l.site_location_id, i.demand_pool_id,
                i.quantity, u.conversion_rate, i.lot_id, lot.expiration_date,
                s.active AND t.nettable AND (
                    i.lot_id IS NULL OR (ls.active AND
                        (lot.expiration_date IS NULL OR lot.expiration_date > $3))
                ) AS nettable
         FROM inventory i
         JOIN inventory_status s ON s.id = i.status_id
         JOIN location l ON l.id = i.location_id
         JOIN location_type t ON t.id = l.type_id
         JOIN item ON item.id = i.item_id
         LEFT JOIN lots lot ON lot.id = i.lot_id
         LEFT JOIN lot_status ls ON ls.id = lot.status_id
         LEFT JOIN unit_of_measure u ON u.id = i.uom_id AND u.uom_type_id = item.uom_type_id
         WHERE NOT i.composite AND i.quantity > 0
        )
        SELECT id, item_id, site_location_id, demand_pool_id, quantity, conversion_rate,
               lot_id, nettable, CASE WHEN nettable AND isfinite(expiration_date)
                   THEN expiration_date - 1 END AS last_usable_date
        FROM stock
        WHERE nettable OR EXISTS (
            SELECT 1 FROM active_lines a WHERE a.supply_inventory_id = stock.id
        )
        ORDER BY id COLLATE "C"
        "#
    ))
    .bind(snapshot_at)
    .bind(timezone)
    .bind(snapshot_date)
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
                lot_id: row.lot_id.map(ExtKey),
                last_usable_date: row.last_usable_date,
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
                expiring: BTreeMap::new(),
                hard_inventory: BTreeMap::new(),
            });
        let free = qty::checked_sub(row.quantity, reserved).map_err(|_| error::quantity())?;
        if reserved > Decimal::ZERO {
            stock.hard_inventory.insert(row.id, reserved);
        }
        if free.is_zero() {
            continue;
        }
        let balance = match (row.lot_id, row.last_usable_date) {
            (Some(id), Some(last_usable_date)) => {
                let lot = stock.expiring.entry(id).or_insert(ExpiringStock {
                    last_usable_date,
                    free_qty: Decimal::ZERO,
                });
                &mut lot.free_qty
            }
            _ => &mut stock.free_qty,
        };
        *balance = qty::checked_add(*balance, free).map_err(|_| error::quantity())?;
    }
    snapshot.opening_stock = opening.into_values().collect();
    Ok(())
}
