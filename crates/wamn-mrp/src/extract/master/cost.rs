//! Reads for the standard cost, without the sourcing graph of a planning run.
//!
//! The planning reads stop at the first cycle or missing value. These reads keep
//! such data, so that one calculation can report all problems.

use cost_core::{CostInput, Name, Names, Rate, RawOperation};

use super::{
    BTreeMap, BomRevisionDef, Decimal, Error, ExtKey, ItemSource, NaiveDate, PgConnection,
    PlanningSnapshot, SourceType, Uuid, candidates, key, load_components, policies, select,
    sources,
};
use crate::persist::uuid;

/// Reads policies, sources and BOMs for the cost of the days from `from` through `through`.
///
/// Each make source gets the active BOM revision that covers all these days. It
/// gets none if several revisions touch them. A component without a quantity or
/// with a unit of another family has quantity or rate zero. The snapshot has no
/// sites, calendars, stock or orders. Use it only for the standard cost.
///
/// # Errors
///
/// Returns database failures and unknown code values.
pub async fn cost_snapshot(
    db: &mut PgConnection,
    timezone: &str,
    from: NaiveDate,
    through: NaiveDate,
) -> Result<PlanningSnapshot, Error> {
    let policies = policies(db).await?;
    let mut sources = sources(db, timezone).await?;
    let by_source = candidates(db, timezone, from, through).await?;
    let mut revisions = BTreeMap::new();
    let make = |source: &&mut ItemSource| source.source_type == SourceType::Make;
    for source in sources.iter_mut().filter(make) {
        let rows = by_source.get(&source.id);
        let Some(revision) = rows.and_then(|rows| select(rows, from, through)) else {
            continue;
        };
        source.bom_revision_id = Some(key(revision.id));
        revisions
            .entry(revision.id)
            .or_insert_with(|| BomRevisionDef {
                id: key(revision.id),
                bom_id: key(revision.bom_id),
                site_location_id: key(revision.site_location_id),
                components: Vec::new(),
            });
    }
    super::load_yields(
        db,
        &mut sources,
        revisions.keys().copied().collect(),
        &Default::default(),
        false,
    )
    .await?;
    load_components(db, &mut revisions, true).await?;
    Ok(PlanningSnapshot {
        open_order_tolerance_days: None,
        combine_start: Default::default(),
        round_up_small_needs: false,
        max_plan_rows: None,
        capacity: None,
        snapshot_date: from,
        display_horizon_date: through,
        calc_horizon_date: through,
        common_pool_id: ExtKey(String::new()),
        scope_subsidiary_id: None,
        sites: Vec::new(),
        calendars: Vec::new(),
        policies,
        sources,
        boms: revisions.into_values().collect(),
        opening_stock: Vec::new(),
        blocked_inventory: Vec::new(),
        supplies: Vec::new(),
        demands: Vec::new(),
        hard_allocations: Vec::new(),
        retained_orders: Default::default(),
    })
}

/// Reads unit costs, rates, normal lots and the operations of the snapshot's revisions.
///
/// Read the snapshot in the same repeatable read transaction.
///
/// # Errors
///
/// Returns database failures.
pub async fn cost_input(
    db: &mut PgConnection,
    snapshot: &PlanningSnapshot,
) -> Result<CostInput, Error> {
    let mut input = CostInput {
        operations: operations(db, snapshot).await?,
        names: Names {
            items: BTreeMap::new(),
            sites: names(db, "SELECT id, number, name FROM location WHERE site").await?,
            work_centers: BTreeMap::new(),
        },
        ..CostInput::default()
    };
    // Costs can have more digits than Decimal holds. Six places are stored.
    let items = sqlx::query_as::<_, (Uuid, String, String, Option<Decimal>)>(
        "SELECT id, number, name, trim_scale(round(unit_cost, 15)) FROM item",
    )
    .fetch_all(&mut *db)
    .await?;
    for (id, number, name, unit_cost) in items {
        let id = key(id);
        if let Some(cost) = unit_cost {
            input.unit_costs.insert(id.clone(), cost);
        }
        let name = Some(name);
        input.names.items.insert(id, Name { number, name });
    }
    let centers = sqlx::query_as::<_, (Uuid, String, String, Option<Decimal>, Option<Decimal>)>(
        "SELECT id, number, name, trim_scale(round(labor_rate, 15)),
                trim_scale(round(overhead_rate, 15))
         FROM work_center",
    )
    .fetch_all(&mut *db)
    .await?;
    for (id, number, name, labor, overhead) in centers {
        let id = key(id);
        input.rates.insert(id.clone(), Rate { labor, overhead });
        let name = Some(name);
        input.names.work_centers.insert(id, Name { number, name });
    }
    let prices = sqlx::query_as::<_, (Uuid, Decimal)>(
        "SELECT id, trim_scale(round(unit_cost, 15)) FROM item_source
         WHERE unit_cost IS NOT NULL",
    )
    .fetch_all(&mut *db)
    .await?;
    let prices = prices.into_iter().map(|(id, price)| (key(id), price));
    input.source_costs = prices.collect();
    let lots = sqlx::query_as::<_, (Uuid, Decimal)>(
        "SELECT id, standard_lot_qty FROM item_source WHERE standard_lot_qty IS NOT NULL",
    )
    .fetch_all(db)
    .await?;
    input.standard_lots = lots.into_iter().map(|(id, lot)| (key(id), lot)).collect();
    Ok(input)
}

async fn names(
    db: &mut PgConnection,
    query: &'static str,
) -> Result<BTreeMap<ExtKey, Name>, Error> {
    let rows = sqlx::query_as::<_, (Uuid, String, Option<String>)>(query)
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, number, name)| (key(id), Name { number, name }))
        .collect())
}

// Unlike the lead time query, keep the routes without a run rate.
// NULL marks an invalid number. Decimal has no nonfinite values and holds 28 digits.
async fn operations(
    db: &mut PgConnection,
    snapshot: &PlanningSnapshot,
) -> Result<BTreeMap<ExtKey, Vec<RawOperation>>, Error> {
    let revisions = snapshot.boms.iter().map(|b| uuid(&b.id));
    let revisions = revisions.collect::<Result<Vec<_>, _>>()?;
    let rows = sqlx::query_as::<_, (Uuid, Uuid, String, Uuid, Option<Decimal>, Option<Decimal>)>(
        "SELECT o.bom_revision_id, o.id, o.number, o.work_center_id,
                CASE WHEN o.setup_time IS NULL THEN 0
                     WHEN o.setup_time >= 0 AND o.setup_time < 1000000000000
                     THEN trim_scale(round(o.setup_time, 15)) END,
                CASE WHEN o.run_rate > 0 AND o.run_rate < 1000000000000
                     THEN trim_scale(round(o.run_rate, 15)) END
         FROM bom_operation o JOIN bom_operation_status s ON s.id = o.status_id
         WHERE o.bom_revision_id = ANY($1) AND s.code = 'active'
         ORDER BY o.bom_revision_id, o.line_number",
    )
    .bind(revisions)
    .fetch_all(db)
    .await?;
    let mut operations = BTreeMap::<_, Vec<_>>::new();
    for (revision, id, number, work_center, setup_s, run_rate) in rows {
        operations
            .entry(key(revision))
            .or_default()
            .push(RawOperation {
                id: key(id),
                number,
                work_center_id: key(work_center),
                setup_s,
                run_rate,
            });
    }
    Ok(operations)
}
