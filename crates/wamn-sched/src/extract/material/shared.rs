//! Free stock and real orders at the instant of the schedule.
use super::{
    Clock, Consumer, Error, Extracted, MaterialContext, MaterialRow, Supply, error, key, lags,
};
use chrono::{DateTime, NaiveDate, Utc};
use mrp_core::{DemandRef, EnabledSupply, PoolNodeKey, SupplyRef, SupplyType};
use sched_core::{
    ExtKey, OrderRef, SchedTime, TransferRef,
    shared::{Nodes, Pool},
};
use sqlx::{PgConnection, Row};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn source(id: &SupplyRef, known: &BTreeSet<TransferRef>) -> Supply {
    match id {
        SupplyRef::External { supply_type, id } => {
            let k = ExtKey(id.0.clone());
            match supply_type {
                SupplyType::WorkOrder => Supply::Order(OrderRef::WorkOrder(k)),
                SupplyType::TransferAwaitingDispatch => {
                    Supply::Transfer(TransferRef::TransferOrderLine(k))
                }
                SupplyType::FirmPlannedOrder
                    if known.contains(&TransferRef::FirmPlannedOrder(k.clone())) =>
                {
                    Supply::Transfer(TransferRef::FirmPlannedOrder(k))
                }
                SupplyType::FirmPlannedOrder => Supply::Order(OrderRef::FirmPlannedOrder(k)),
                _ => Supply::External,
            }
        }
        _ => Supply::Inventory,
    }
}
fn node(item: Uuid, site: Uuid, pool: Uuid) -> PoolNodeKey {
    PoolNodeKey {
        item_id: mrp_core::ExtKey(item.to_string()),
        site_location_id: mrp_core::ExtKey(site.to_string()),
        demand_pool_id: mrp_core::ExtKey(pool.to_string()),
    }
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    run: Uuid,
    data: &mut Extracted,
    context: &MaterialContext<'_>,
    known: &BTreeSet<TransferRef>,
) -> Result<Vec<MaterialRow>, Error> {
    let mut options = wamn_mrp::extract::ExtractOptions::new(clock.snapshot_at);
    // Read live dates with the preference of the published plan.
    let (scenario, sales_date): (String, String) =
        sqlx::query_as("SELECT forecast_scenario, sales_date FROM mrp_run WHERE id=$1")
            .bind(run)
            .fetch_one(&mut *db)
            .await?;
    options.forecast_scenario = scenario;
    options.read_through = Some(
        sqlx::query_scalar(concat!(
            "SELECT ",
            wamn_mrp::planning_date_sql!("$1", "$2::text")
        ))
        .bind(clock.to_utc(data.snapshot.config.horizon_end_at)?)
        .bind(&data.planning_timezone)
        .fetch_one(&mut *db)
        .await?,
    );
    let jobs = data
        .snapshot
        .orders
        .iter()
        .filter_map(|o| match &o.order_ref {
            OrderRef::WorkOrder(id) => Some(crate::convert::uuid(id)),
            _ => None,
        })
        .collect::<Result<_, _>>()?;
    let ejected = data
        .ejected_orders
        .iter()
        .filter_map(|e| match &e.order.order_ref {
            OrderRef::WorkOrder(id) => Some(crate::convert::uuid(id)),
            _ => None,
        })
        .collect::<Result<_, _>>()?;
    let live = wamn_mrp::extract::schedule_material(db, &options, &sales_date, &jobs, &ejected)
        .await
        .map_err(|e| error::invalid_result(e.to_string()))?;
    let snapshot = &live;
    let nodes = Nodes::new(&data.snapshot, context);
    let mut pools = BTreeMap::new();
    let mut rows = Vec::new();
    let sales = super::sales::live(db).await?;
    let mut positions = BTreeMap::new();
    let items: BTreeMap<String, String> = sqlx::query_as("SELECT id::text,number::text FROM item")
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .collect();
    let steps: BTreeMap<String, Uuid> =
        sqlx::query_as("SELECT id::text,work_order_operation_id FROM work_order_operation_line")
            .fetch_all(&mut *db)
            .await?
            .into_iter()
            .collect();
    let firm_steps: BTreeMap<String, Uuid> =
        sqlx::query_as("SELECT l.id::text,coalesce(l.consuming_operation_id,b.bom_operation_id) FROM mrp_firm_planned_order_line l LEFT JOIN bom_operation_line b ON b.id=l.bom_operation_line_id WHERE coalesce(l.consuming_operation_id,b.bom_operation_id) IS NOT NULL")
            .fetch_all(&mut *db)
            .await?
            .into_iter()
            .collect();
    let lots = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT inv.id::text, l.id::text, i.number::text, l.expiration_at::text
         FROM inventory inv JOIN lot l ON l.id=inv.lot_id JOIN item i ON i.id=l.item_id
         WHERE l.expiration_at < 'infinity'",
    )
    .fetch_all(&mut *db)
    .await?;
    let lots: BTreeMap<_, _> = lots
        .into_iter()
        .map(|(inv, id, item, expiration_at)| {
            (
                inv,
                super::LotUse {
                    id,
                    item,
                    expiration_at,
                },
            )
        })
        .collect();
    let past: Vec<_> = snapshot
        .demands
        .iter()
        .map(|r| r.need_date)
        .filter(|d| *d < snapshot.snapshot_date)
        .collect();
    let dates = sqlx::query(
        concat!("WITH local_dates AS (
            SELECT DISTINCT d::date AS day, $1::text AS zone FROM (
                SELECT generate_series($2::date::timestamp, $3::date::timestamp + interval '1 day', interval '1 day') AS d
                UNION ALL SELECT unnest($4::date[])::timestamp
                UNION ALL SELECT need_date::timestamp FROM mrp_requirement WHERE mrp_run_id=$5 AND need_date<$2
                UNION ALL SELECT (unnest($4::date[]) + 1)::timestamp
            ) dates
         )",
         include_str!("../../../../wamn-mrp/src/extract/day_starts.sql"),
         "SELECT l.id::text AS site, day AS local_date, start_at AS midnight,
                CASE WHEN coalesce(p.receiving_cutoff_time,time '00:00') = time '00:00' THEN start_at
                     WHEN p.receiving_cutoff_time = time '24:00' THEN ", wamn_mrp::day_start_sql!("day + 1", "$1"), "
                     ELSE (day + p.receiving_cutoff_time) AT TIME ZONE $1 END AS ready
         FROM location l LEFT JOIN sched_site_policy p ON p.site_location_id=l.id
         CROSS JOIN day_starts WHERE l.id=l.site_location_id"),
    )
    .bind(&data.planning_timezone)
    .bind(snapshot.snapshot_date)
    .bind(snapshot.calc_horizon_date)
    .bind(past)
    .bind(run)
    .fetch_all(&mut *db)
    .await?;
    let mut times = BTreeMap::new();
    for r in dates {
        let time = |at: DateTime<Utc>| clock.to_sched(at);
        times.insert(
            (
                r.try_get::<String, _>("site")?,
                r.try_get::<NaiveDate, _>("local_date")?,
            ),
            (time(r.try_get("midnight")?)?, time(r.try_get("ready")?)?),
        );
    }
    let time = |n: &PoolNodeKey, d: NaiveDate| {
        times
            .get(&(n.site_location_id.0.clone(), d))
            .copied()
            .unwrap_or_else(|| {
                let at = if d < snapshot.snapshot_date {
                    SchedTime(0)
                } else {
                    SchedTime(i64::MAX)
                };
                (at, at)
            })
    };
    let pool_for = |n: &PoolNodeKey| {
        let mut p = Pool::new(items.get(&n.item_id.0).unwrap_or(&n.item_id.0));
        p.item_id = ExtKey(n.item_id.0.clone());
        p
    };
    for p in mrp_core::shared::pools(snapshot).map_err(|e| error::invalid_result(e.to_string()))? {
        let mut pool = pool_for(&p.node);
        for r in p.supplies {
            let supply = source(&r.source, known);
            if context.ejected.contains_key(&supply) {
                pool.ejected = Some(supply);
                continue;
            }
            if let Some(k) = nodes.maker(&supply) {
                pool.output(k, r.quantity, None);
            } else {
                if r.uncertain {
                    continue;
                }
                let last = r
                    .last
                    .and_then(|d| d.succ_opt())
                    .map(|d| SchedTime(time(&p.node, d).0.0.saturating_sub(1)));
                pool.receipt(
                    if r.name.is_empty() { "stock" } else { &r.name },
                    r.quantity,
                    r.ready.map_or(SchedTime(0), |d| time(&p.node, d).1),
                    last,
                );
            }
        }
        for (r, qty) in p.needs {
            if let Some(&(line_id, order_id, customer_id)) = sales.get(&r.demand) {
                let hard = p
                    .hard
                    .iter()
                    .filter(|g| g.requirement_id == r.id)
                    .filter_map(|g| {
                        let supply = source(&g.supply, known);
                        if nodes.maker(&supply).is_some() || context.ejected.contains_key(&supply) {
                            Some((supply, None))
                        } else if !g.supply_uncertain && supply != Supply::Inventory {
                            Some((
                                Supply::Inventory,
                                Some(time(&p.node, g.effective_avail_date?).1),
                            ))
                        } else {
                            None
                        }
                    });
                if qty.is_zero() && hard.clone().next().is_none() {
                    continue;
                }
                let item_id = crate::convert::uuid(&ExtKey(p.node.item_id.0.clone()))?;
                let site_location_id =
                    crate::convert::uuid(&ExtKey(p.node.site_location_id.0.clone()))?;
                let i = *positions.entry(line_id).or_insert_with(|| {
                    let i = data.sales.len();
                    data.sales.push(super::sales::SaleLine {
                        line_id,
                        order_id,
                        customer_id,
                        item_id,
                        site_location_id,
                        need_dates: Vec::new(),
                        sale: Default::default(),
                    });
                    i
                });
                let line = &mut data.sales[i];
                let need_end_at =
                    time(&p.node, r.need_date.succ_opt().ok_or_else(error::horizon)?).0;
                let mut link = |supply| {
                    line.need_dates.push(r.need_date);
                    line.sale.supplies.push(sched_core::explain::SaleSupply {
                        supply,
                        need_end_at,
                    });
                    line.need_dates.len() - 1
                };
                for (supply, date) in hard {
                    let release = link(supply);
                    if let Some(t) = date {
                        pool.reserved_sales.push((i, release, t));
                    }
                }
                if !qty.is_zero() {
                    let release = link(Supply::Inventory);
                    pool.sales
                        .push((time(&p.node, r.need_date).0, i, release, qty));
                }
                continue;
            }
            let consumer = match (&r.demand, r.enables_supply) {
                (DemandRef::WorkOrderOperationLine(line), Some(EnabledSupply::WorkOrder(id))) => {
                    Consumer::Order(
                        OrderRef::WorkOrder(ExtKey(id.0)),
                        steps.get(&line.0).copied().map(key),
                    )
                }
                (DemandRef::TransferOrderLine(id), _) => {
                    Consumer::Transfer(TransferRef::TransferOrderLine(ExtKey(id.0.clone())))
                }
                (
                    DemandRef::FirmPlannedOrderLine(line),
                    Some(EnabledSupply::FirmPlannedOrder(id)),
                ) => {
                    let id = ExtKey(id.0);
                    let trip = TransferRef::FirmPlannedOrder(id.clone());
                    if known.contains(&trip) {
                        Consumer::Transfer(trip)
                    } else {
                        Consumer::Order(
                            OrderRef::FirmPlannedOrder(id),
                            firm_steps.get(&line.0).copied().map(key),
                        )
                    }
                }
                _ => continue,
            };
            if let Some(k) = nodes.consumer(consumer.clone())
                && !qty.is_zero()
            {
                nodes.need(&mut pool, k, qty);
            }
            for peg in p.hard.iter().filter(|peg| peg.requirement_id == r.id) {
                rows.push(MaterialRow {
                    consumer: consumer.clone(),
                    line: format!("{:?}", r.demand),
                    item: None,
                    growth: None,
                    lot: match &peg.supply {
                        SupplyRef::HardInventory { inventory_id } => {
                            lots.get(&inventory_id.0).cloned()
                        }
                        _ => None,
                    },
                    lot_operation: None,
                    has_unassigned: Some(false),
                    supply: source(&peg.supply, known),
                    uncertain: peg.supply_uncertain,
                    ready_at: peg.effective_avail_date.map(|d| time(&p.node, d).1),
                });
            }
        }
        pools.insert(p.node, pool);
    }
    for row in sqlx::query(concat!(
        "WITH RECURSIVE needs AS (SELECT * FROM mrp_requirement WHERE mrp_run_id=$1),",
        include_str!("operations.sql"),
        ",",
        include_str!("planned.sql")
    ))
    .bind(run)
    .fetch_all(&mut *db)
    .await?
    {
        let n = node(
            row.try_get("item_id")?,
            row.try_get("site_location_id")?,
            row.try_get("demand_pool_id")?,
        );
        let pool = pools.entry(n.clone()).or_insert_with(|| pool_for(&n));
        let id = key(row.try_get("id")?);
        let qty = row.try_get("quantity")?;
        let transfer = row.try_get::<&str, _>("order_type")? == "transfer";
        let day = row.try_get::<Option<NaiveDate>, _>("day")?;
        if row.try_get::<bool, _>("input")? {
            let consumer = if transfer {
                Consumer::Transfer(TransferRef::PlannedOrder(id))
            } else {
                Consumer::Order(
                    OrderRef::PlannedOrder(id),
                    row.try_get::<Option<Uuid>, _>("operation")?.map(key),
                )
            };
            if let Some(k) = nodes.consumer(consumer) {
                nodes.need(pool, k, qty);
            }
        } else {
            let s = if transfer {
                Supply::Transfer(TransferRef::PlannedOrder(id.clone()))
            } else {
                Supply::Order(OrderRef::PlannedOrder(id.clone()))
            };
            if context.ejected.contains_key(&s) {
                pool.ejected = Some(s);
                continue;
            }
            if let Some(k) = nodes.maker(&s) {
                pool.output(k, qty, None);
            } else if let Some(d) = day {
                pool.receipt(&id.0, qty, time(&n, d).1, None);
            }
        }
    }
    // A missing sale can name an ejected job. It supplies no units.
    if !ejected.is_empty() {
        for (id, item, site, group) in sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid)>(
            "SELECT id, item_id, site_location_id, demand_pool_id
             FROM work_order WHERE id = ANY($1) ORDER BY id",
        )
        .bind(ejected.into_iter().collect::<Vec<_>>())
        .fetch_all(&mut *db)
        .await?
        {
            if let Some(pool) = pools.get_mut(&node(item, site, group)) {
                pool.ejected = Some(Supply::Order(OrderRef::WorkOrder(key(id))));
            }
        }
    }
    let suppliers = pools
        .values()
        .flat_map(|p| p.outputs.iter().map(|r| &r.0))
        .collect();
    let delays = lags(db, &data.snapshot, &suppliers).await?;
    for mut p in pools.into_values() {
        for (k, _, lag) in &mut p.outputs {
            *lag = delays.get(k).cloned();
        }
        if !p.needs.is_empty() || !p.sales.is_empty() || !p.reserved_sales.is_empty() {
            data.snapshot.pools.push(p);
        }
    }
    Ok(rows)
}
