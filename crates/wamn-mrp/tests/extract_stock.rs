mod common;

use std::collections::BTreeMap;

use chrono::{DateTime, TimeDelta, Utc};
use common::allocation::{Demand, Supply};
use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::{BlockedInventory, ExpiringStock, ExtKey, PoolNodeKey, fixture::day, plan};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{ExtractOptions, extract};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn options() -> ExtractOptions {
    ExtractOptions::new(snapshot_at())
}

fn node(f: &Fixture, item: Uuid) -> PoolNodeKey {
    PoolNodeKey {
        item_id: ExtKey(item.to_string()),
        site_location_id: ExtKey(f.site.id.to_string()),
        demand_pool_id: ExtKey(f.demand_pool.to_string()),
    }
}

async fn part(f: &Fixture) -> sqlx::Result<Uuid> {
    let item = f.item("part").await?;
    f.buy(item, 2).await?;
    Ok(item)
}

async fn assign_lot(
    f: &Fixture,
    item: Uuid,
    inventory: &[&str],
    status: &str,
    expiration_at: Option<DateTime<Utc>>,
) -> sqlx::Result<ExtKey> {
    let id: String = sqlx::query_scalar(
        "INSERT INTO lot (item_id, status_id, expiration_at)
         VALUES ($1, (SELECT id FROM lot_status WHERE code = $2), $3) RETURNING id",
    )
    .bind(item)
    .bind(status)
    .bind(expiration_at)
    .fetch_one(&f.pool)
    .await?;
    sqlx::query("UPDATE inventory SET lot_id = $1 WHERE id = ANY($2)")
        .bind(&id)
        .bind(inventory)
        .execute(&f.pool)
        .await?;
    Ok(ExtKey(id))
}

// Give each lock its own header so tests can vary expiry and status independently.
async fn reserve(
    f: &Fixture,
    item: Uuid,
    inventory: &str,
    label: &str,
    quantity: i32,
) -> sqlx::Result<(Uuid, Uuid)> {
    let order = f.sales_order(&format!("sale-{label}")).await?;
    let sale = f.sales_line(order, 1, item, quantity, 0, 1).await?;
    let header = f.allocation(label).await?;
    let line = f
        .lock(
            header,
            1,
            item,
            Supply::Inventory(inventory),
            Demand::Sales(sale, None),
            quantity,
        )
        .await?;
    Ok((header, line))
}

#[sqlx::test(migrations = "../../migrations")]
async fn free_balances_group_by_item_site_and_pool_in_either_insert_order(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let second_item = f.item("second-part").await?;
    f.buy(second_item, 2).await?;
    let mut bin = f.clone();
    bin.site.bin = sqlx::query_scalar(
        "INSERT INTO location (subsidiary_id, number, type_id, parent_location_id,
                               site_location_id, status_id)
         SELECT subsidiary_id, 'second-bin', type_id, parent_location_id, site_location_id, status_id
         FROM location WHERE id = $1 RETURNING id",
    )
    .bind(f.site.bin)
    .fetch_one(&pool)
    .await?;
    let mut other = f.clone();
    let subsidiary = f.subsidiary("other").await?;
    other.site = f.site("remote", subsidiary, 127).await?;
    other.policy(item, Policy::default()).await?;
    other.buy(item, 3).await?;
    let mut project = f.clone();
    project.demand_pool = f.project_pool("project").await?;
    let mut rows = [
        (&other, "remote", item, 9),
        (&project, "project", item, 5),
        (&bin, "second", item, 4),
        (&f, "first", item, 3),
        (&f, "same-bin", second_item, 6),
    ];
    for (fixture, label, item, quantity) in rows {
        fixture.stock(label, item, quantity).await?;
    }

    let opts = ExtractOptions {
        scope_subsidiary_id: Some(f.site.subsidiary),
        ..options()
    };
    let first = extract(&pool, &opts).await?.snapshot;
    // Extraction retains the other subsidiary even in a scoped simulation.
    let expected = BTreeMap::from([
        (node(&f, item), Decimal::from(7)),
        (node(&f, second_item), Decimal::from(6)),
        (node(&project, item), Decimal::from(5)),
        (node(&other, item), Decimal::from(9)),
    ]);
    let actual: Vec<_> = first
        .opening_stock
        .iter()
        .map(|s| (s.node.clone(), s.free_qty))
        .collect();
    assert_eq!(actual, expected.into_iter().collect::<Vec<_>>());
    assert!(
        first
            .opening_stock
            .iter()
            .all(|s| s.hard_inventory.is_empty())
    );
    assert!(first.blocked_inventory.is_empty());
    plan(&first)?;
    assert_eq!(first, extract(&pool, &opts).await?.snapshot);

    sqlx::query("DELETE FROM inventory WHERE item_id IN ($1, $2)")
        .bind(item)
        .bind(second_item)
        .execute(&pool)
        .await?;
    rows.reverse();
    for (fixture, label, item, quantity) in rows {
        fixture.stock(label, item, quantity).await?;
    }
    assert_eq!(first, extract(&pool, &opts).await?.snapshot);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn case_stock_and_piece_locks_share_the_base_unit(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let id = cases.stock("cartons", item, 2).await?;
    let free = extract(&pool, &options()).await?.snapshot;
    assert_eq!(free.opening_stock[0].free_qty, 24.into());

    reserve(&f, item, &id, "pieces", 4).await?;
    reserve(&cases, item, &id, "case", 1).await?;
    let data = extract(&pool, &options()).await?;
    let stock = &data.snapshot.opening_stock[0];
    assert_eq!(stock.free_qty, 8.into());
    assert_eq!(
        stock.hard_inventory,
        BTreeMap::from([(ExtKey(id), 16.into())])
    );
    assert!(data.warnings.is_empty());
    plan(&data.snapshot)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_open_active_unexpired_lock_quantities_reduce_free_stock(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let id = f.stock("bin", item, 10).await?;
    let (live, partial) = reserve(&f, item, &id, "partial", 7).await?;
    sqlx::query("UPDATE allocation_line SET consumed_quantity = 3 WHERE id = $1")
        .bind(partial)
        .execute(&pool)
        .await?;
    let (expired, _) = reserve(&f, item, &id, "expired", 1).await?;
    for (header, expiry) in [(live, at(1)), (expired, snapshot_at())] {
        sqlx::query("UPDATE allocation SET expires_at = $2 WHERE id = $1")
            .bind(header)
            .bind(expiry)
            .execute(&pool)
            .await?;
    }
    let (_, rolled) = reserve(&f, item, &id, "rolled", 2).await?;
    sqlx::query(
        "UPDATE allocation_line SET status_id =
                 (SELECT id FROM allocation_line_status WHERE code = 'rolled_over') WHERE id = $1",
    )
    .bind(rolled)
    .execute(&pool)
    .await?;
    let (closed, _) = reserve(&f, item, &id, "closed", 1).await?;
    sqlx::query(
        "UPDATE allocation SET status_id =
                 (SELECT id FROM allocation_status WHERE code = 'closed') WHERE id = $1",
    )
    .bind(closed)
    .execute(&pool)
    .await?;

    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.is_empty());
    assert_eq!(data.snapshot.opening_stock.len(), 1);
    let stock = &data.snapshot.opening_stock[0];
    assert_eq!(stock.free_qty, 6.into());
    assert_eq!(
        stock.hard_inventory,
        BTreeMap::from([(ExtKey(id), 4.into())])
    );
    plan(&data.snapshot)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_status_or_non_nettable_location_keeps_only_locked_stock(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    // Isolate the two reasons an identity can be blocked.
    let inspection = f.inspection_stock("z-status", item, 10).await?;
    sqlx::query("UPDATE inventory SET location_id = $2 WHERE id = $1")
        .bind(&inspection)
        .bind(f.site.bin)
        .execute(&pool)
        .await?;
    let mut hold = f.clone();
    hold.site.bin = f.site.inspection;
    let location = hold.stock("a-location", item, 8).await?;
    f.inspection_stock("unreserved", item, 9).await?;

    let unlocked = extract(&pool, &options()).await?.snapshot;
    assert!(unlocked.opening_stock.is_empty());
    assert!(unlocked.blocked_inventory.is_empty());

    reserve(&f, item, &inspection, "inspection", 4).await?;
    reserve(&f, item, &location, "hold", 3).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert!(s.opening_stock.is_empty());
    assert_eq!(
        s.blocked_inventory,
        [
            BlockedInventory {
                inventory_id: ExtKey(location),
                node: node(&f, item),
                quantity: 3.into(),
            },
            BlockedInventory {
                inventory_id: ExtKey(inspection),
                node: node(&f, item),
                quantity: 4.into(),
            },
        ]
    );
    plan(&s)?;
    Ok(())
}

async fn check_blocked_lots(pool: PgPool, lots: &[(&str, Option<DateTime<Utc>>)]) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let mut ids = Vec::new();
    for (index, &(status, expiration)) in lots.iter().enumerate() {
        let id = f.stock(&format!("{status}-{index}"), item, 10).await?;
        assign_lot(&f, item, &[&id], status, expiration).await?;
        ids.push(id);
    }
    let unlocked = extract(&pool, &options()).await?.snapshot;
    assert!(unlocked.opening_stock.is_empty());
    assert!(unlocked.blocked_inventory.is_empty());

    let mut blocked = Vec::new();
    for id in ids {
        reserve(&f, item, &id, &id, 3).await?;
        blocked.push(BlockedInventory {
            inventory_id: ExtKey(id),
            node: node(&f, item),
            quantity: 3.into(),
        });
    }
    let snapshot = extract(&pool, &options()).await?.snapshot;
    assert!(snapshot.opening_stock.is_empty());
    assert_eq!(snapshot.blocked_inventory, blocked);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn held_and_closed_lots_keep_only_blocked_reservations(pool: PgPool) -> TestResult {
    check_blocked_lots(pool, &[("closed", None), ("hold", None)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn expired_lot_keeps_only_blocked_reservations(pool: PgPool) -> TestResult {
    let noon = at(0) + TimeDelta::hours(12);
    check_blocked_lots(pool, &[("active", Some(at(0))), ("active", Some(noon))]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn infinite_lot_expirations_preserve_free_and_blocked_stock(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let mut blocked = Vec::new();
    for (label, status, expiration, reserved) in [
        ("expired", "active", "-infinity", 3),
        ("held", "hold", "infinity", 4),
        ("unlimited", "active", "infinity", 0),
    ] {
        let id = f.stock(label, item, 10).await?;
        let lot = assign_lot(&f, item, &[&id], status, None).await?;
        sqlx::query("UPDATE lot SET expiration_at = $1::text::timestamptz WHERE id = $2")
            .bind(expiration)
            .bind(lot.0)
            .execute(&pool)
            .await?;
        if reserved > 0 {
            reserve(&f, item, &id, label, reserved).await?;
            blocked.push(BlockedInventory {
                inventory_id: ExtKey(id),
                node: node(&f, item),
                quantity: reserved.into(),
            });
        }
    }
    let snapshot = extract(&pool, &options()).await?.snapshot;
    assert_eq!(snapshot.blocked_inventory, blocked);
    assert_eq!(snapshot.opening_stock.len(), 1);
    let stock = &snapshot.opening_stock[0];
    assert_eq!(stock.free_qty, 10.into());
    assert!(stock.expiring.is_empty());
    assert!(stock.hard_inventory.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_expiration_uses_the_planning_timezone(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    sqlx::query("UPDATE system_setting SET timezone = 'America/New_York'")
        .execute(&pool)
        .await?;
    let early = f.stock("early", item, 3).await?;
    let late = f.stock("late", item, 6).await?;
    let early_at = at(10) + TimeDelta::hours(3);
    let late_at = at(10) + TimeDelta::hours(12);
    let a = assign_lot(&f, item, &[&early], "active", Some(early_at)).await?;
    let b = assign_lot(&f, item, &[&late], "active", Some(late_at)).await?;
    let opts = ExtractOptions::new(at(8) + TimeDelta::hours(12));
    let snapshot = extract(&pool, &opts).await?.snapshot;
    assert_eq!(snapshot.snapshot_date, day(8));
    let stock = &snapshot.opening_stock[0];
    assert_eq!(stock.expiring[&a].last_usable_date, day(8));
    assert_eq!(stock.expiring[&b].last_usable_date, day(9));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_rows_sum_in_base_units_and_undated_stock_stays_in_free_qty(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let case = cases.stock("case", item, 1).await?;
    let pieces = f.stock("pieces", item, 3).await?;
    let lot = assign_lot(&f, item, &[&case, &pieces], "active", Some(at(5))).await?;
    let undated = f.stock("undated", item, 7).await?;
    assign_lot(&f, item, &[&undated], "active", None).await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    assert_eq!(snapshot.opening_stock.len(), 1);
    let stock = &snapshot.opening_stock[0];
    assert_eq!(stock.free_qty, 7.into());
    assert_eq!(
        stock.expiring,
        BTreeMap::from([(
            lot,
            ExpiringStock {
                last_usable_date: day(4),
                free_qty: 15.into(),
            }
        )])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn expiring_lot_keeps_reserved_units_in_hard_inventory(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let id = f.stock("pieces", item, 10).await?;
    let lot = assign_lot(&f, item, &[&id], "active", Some(at(1))).await?;
    reserve(&f, item, &id, "partial", 4).await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    let stock = &snapshot.opening_stock[0];
    assert_eq!(
        stock.hard_inventory,
        BTreeMap::from([(ExtKey(id.clone()), 4.into())])
    );
    assert_eq!(stock.free_qty, Decimal::ZERO);
    assert_eq!(stock.expiring[&lot].free_qty, 6.into());

    reserve(&f, item, &id, "rest", 6).await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    let stock = &snapshot.opening_stock[0];
    assert!(stock.expiring.is_empty());
    assert_eq!(
        stock.hard_inventory,
        BTreeMap::from([(ExtKey(id), 10.into())])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn excessive_reservations_clamp_per_identity_and_warn(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let id = f.stock("short", item, 10).await?;
    reserve(&f, item, &id, "first", 6).await?;
    reserve(&f, item, &id, "second", 5).await?;
    let data = extract(&pool, &options()).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains(&id));
    assert_eq!(data.snapshot.opening_stock.len(), 1);
    let stock = &data.snapshot.opening_stock[0];
    assert_eq!(stock.free_qty, Decimal::ZERO);
    assert_eq!(
        stock.hard_inventory,
        BTreeMap::from([(ExtKey(id), 10.into())])
    );
    plan(&data.snapshot)?;
    assert_eq!(data, extract(&pool, &options()).await?);

    // A shortfall on one identity cannot consume another identity's free balance.
    let other = f.stock("other", item, 10).await?;
    reserve(&f, item, &other, "third", 4).await?;
    let mixed = extract(&pool, &options()).await?;
    assert_eq!(mixed.warnings, data.warnings);
    assert_eq!(mixed.snapshot.opening_stock.len(), 1);
    let stock = &mixed.snapshot.opening_stock[0];
    assert_eq!(stock.free_qty, 6.into());
    assert_eq!(stock.hard_inventory.len(), 2);
    assert_eq!(stock.hard_inventory[&ExtKey(other)], Decimal::from(4));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn in_transit_inventory_contributes_only_its_locked_quantity(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    f.stock("empty", item, 0).await?;
    sqlx::query(
        "INSERT INTO inventory (id, composite, location_id, type_id, status_id)
         VALUES ('BOX', true, $1, (SELECT id FROM inventory_type WHERE code = 'composite'),
                 (SELECT id FROM inventory_status WHERE code = 'active'))",
    )
    .bind(f.site.bin)
    .execute(&pool)
    .await?;
    let transit = f.stock("transit", item, 12).await?;
    sqlx::query(
        "UPDATE inventory SET status_id =
                 (SELECT id FROM inventory_status WHERE code = 'in_transit') WHERE id = $1",
    )
    .bind(&transit)
    .execute(&pool)
    .await?;
    let unlocked = extract(&pool, &options()).await?.snapshot;
    assert!(unlocked.opening_stock.is_empty());
    assert!(unlocked.blocked_inventory.is_empty());

    reserve(&f, item, &transit, "moving", 3).await?;
    let data = extract(&pool, &options()).await?;
    assert!(data.snapshot.opening_stock.is_empty());
    assert_eq!(
        data.snapshot.blocked_inventory,
        [BlockedInventory {
            inventory_id: ExtKey(transit),
            node: node(&f, item),
            quantity: 3.into(),
        }]
    );
    assert!(data.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn incompatible_stock_and_lock_units_are_rejected(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = part(&f).await?;
    let mut other = f.clone();
    (other.uom, _) = f.units("length").await?;
    let id = other.stock("wrong-unit", item, 10).await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_wrong_uom())
    );
    sqlx::query("UPDATE inventory SET uom_id = $1 WHERE id = $2")
        .bind(f.uom)
        .bind(&id)
        .execute(&pool)
        .await?;
    reserve(&other, item, &id, "lock", 3).await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_wrong_uom())
    );
    Ok(())
}
