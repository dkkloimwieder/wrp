//! Ordered catalog reads for the master-data portion of a snapshot.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{
    BomComponentLine, BomRevisionDef, CalendarDef, CapacityInput, CapacityOperation, ExtKey,
    ItemPlanningPolicy, ItemSource, LotSizingRule, PlanningMethod, PlanningSnapshot,
    SafetyStockPolicy, SiteDef, SourceType,
};
use rust_decimal::Decimal;
use sqlx::{PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

pub(super) mod cost;

use super::{duration, horizon, key};
use crate::{Error, error};

pub(super) async fn sites(
    db: &mut PgConnection,
    mut editing: Option<&mut super::catalog::Faults>,
) -> Result<Vec<SiteDef>, Error> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid, Option<Uuid>, bool)>(
        "SELECT l.id, l.subsidiary_id, c.id, coalesce(c.active, false)
         FROM location l LEFT JOIN location_calendar lc ON lc.site_location_id = l.id
         LEFT JOIN calendar c ON c.id = lc.calendar_id
         WHERE l.site ORDER BY l.id",
    )
    .fetch_all(db)
    .await?;
    let mut sites = Vec::with_capacity(rows.len());
    for (site, owner, calendar, active) in rows {
        let calendar_id = match calendar {
            Some(id) if active => key(id),
            _ => {
                let Some(faults) = &mut editing else {
                    return Err(error::missing_calendar(site));
                };
                faults.sites.push(site);
                // Without a stand-in, CalendarIndex reports each route of the site.
                if !faults.stand_in {
                    continue;
                }
                calendar.map_or_else(stand_in, key)
            }
        };
        sites.push(SiteDef {
            site_location_id: key(site),
            subsidiary_id: key(owner),
            calendar_id,
        });
    }
    Ok(sites)
}

fn stand_in() -> ExtKey {
    ExtKey("stand-in".into())
}

/// Reads the active calendars in use.
///
/// With `stand_ins`, a site also keeps its inactive calendar, and a calendar
/// without closed days serves the sites that have none. An edit that repairs
/// such a site then meets the same items and dates before and after.
pub(super) async fn calendars(
    db: &mut PgConnection,
    stand_ins: bool,
) -> Result<Vec<CalendarDef>, Error> {
    let rows = sqlx::query(
        "SELECT c.id, c.workday_mask, e.exception_date, e.working_day
         FROM calendar c LEFT JOIN calendar_exception e ON e.calendar_id = c.id
         WHERE (c.active OR ($1 AND EXISTS (
             SELECT 1 FROM location_calendar lc WHERE lc.calendar_id = c.id))) AND (
             EXISTS (SELECT 1 FROM location_calendar lc WHERE lc.calendar_id = c.id)
             OR EXISTS (SELECT 1 FROM vendor_calendar vc JOIN item_source s ON s.vendor_id = vc.vendor_id
                        WHERE vc.calendar_id = c.id AND s.active)
             OR EXISTS (SELECT 1 FROM vendor_calendar vc
                        JOIN purchase_order h ON h.vendor_id = vc.vendor_id
                        JOIN purchase_order_status hs ON hs.id = h.status_id
                        JOIN purchase_order_line l ON l.purchase_order_id = h.id
                        JOIN purchase_order_line_status ls ON ls.id = l.status_id
                        WHERE vc.calendar_id = c.id AND hs.open AND ls.open))
         ORDER BY c.id, e.exception_date",
    )
    .bind(stand_ins)
    .fetch_all(db)
    .await?;
    let mut calendars = BTreeMap::new();
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let mask: i16 = row.try_get("workday_mask")?;
        let workday_mask = u8::try_from(mask).map_err(|_| error::unknown("workday mask", mask))?;
        let def = calendars.entry(id).or_insert_with(|| CalendarDef {
            id: key(id),
            workday_mask,
            exceptions: BTreeMap::new(),
        });
        if let Some(date) = row.try_get("exception_date")? {
            def.exceptions.insert(date, row.try_get("working_day")?);
        }
    }
    let mut calendars: Vec<_> = calendars.into_values().collect();
    if stand_ins {
        calendars.push(CalendarDef {
            id: stand_in(),
            workday_mask: 127,
            exceptions: BTreeMap::new(),
        });
    }
    Ok(calendars)
}

pub(super) fn days(field: &'static str, value: i32) -> Result<u32, Error> {
    u32::try_from(value).map_err(|_| error::unknown(field, value))
}

pub(super) async fn policies(db: &mut PgConnection) -> Result<Vec<ItemPlanningPolicy>, Error> {
    let rows = sqlx::query(
        "SELECT p.item_id, p.site_location_id, i.number AS item_number, l.number AS site_number,
                planning_method, phantom, pool_isolated,
                requires_engineering_def, gr_processing_days, lot_sizing_rule, fixed_order_qty,
                period_order_days, combine_days, safety_stock_qty, safety_stock_policy, reorder_point_qty,
                max_stock_qty, planning_time_fence_days, reschedule_in_dampener_days,
                reschedule_out_dampener_days, forecast_consume_back_days, forecast_consume_fwd_days,
                y.whole_units
         FROM item_planning_policy p
         JOIN item i ON i.id = p.item_id
         JOIN unit_of_measure_type y ON y.id = i.uom_type_id
         JOIN location l ON l.id = p.site_location_id
         ORDER BY p.item_id, p.site_location_id",
    )
    .fetch_all(db)
    .await?;
    rows.iter().map(policy).collect()
}

fn policy(row: &PgRow) -> Result<ItemPlanningPolicy, Error> {
    let count = |field| days(field, row.try_get(field)?);
    Ok(ItemPlanningPolicy {
        durable_key: format!(
            "{}\0{}",
            row.try_get::<&str, _>("item_number")?,
            row.try_get::<&str, _>("site_number")?
        ),
        item_id: key(row.try_get("item_id")?),
        whole_units: row.try_get("whole_units")?,
        site_location_id: key(row.try_get("site_location_id")?),
        planning_method: match row.try_get("planning_method")? {
            "none" => PlanningMethod::None,
            "mrp" => PlanningMethod::Mrp,
            "rop" => PlanningMethod::Rop,
            other => return Err(error::unknown("planning method", other)),
        },
        phantom: row.try_get("phantom")?,
        pool_isolated: row.try_get("pool_isolated")?,
        requires_engineering_def: row.try_get("requires_engineering_def")?,
        gr_processing_days: count("gr_processing_days")?,
        lot_sizing_rule: match row.try_get("lot_sizing_rule")? {
            "l4l" => LotSizingRule::L4l,
            "foq" => LotSizingRule::Foq,
            "poq" => LotSizingRule::Poq,
            "min_max" => LotSizingRule::MinMax,
            other => return Err(error::unknown("lot sizing rule", other)),
        },
        fixed_order_qty: row.try_get("fixed_order_qty")?,
        combine_days: count("combine_days")?,
        // Only the simulation sets it. The item tables have no column.
        order_early_days: 0,
        period_order_days: row
            .try_get::<Option<i32>, _>("period_order_days")?
            .map(|n| days("period_order_days", n))
            .transpose()?,
        safety_stock_qty: row.try_get("safety_stock_qty")?,
        safety_stock_policy: match row.try_get("safety_stock_policy")? {
            "soft" => SafetyStockPolicy::Soft,
            "hard" => SafetyStockPolicy::Hard,
            other => return Err(error::unknown("safety stock policy", other)),
        },
        reorder_point_qty: row.try_get("reorder_point_qty")?,
        max_stock_qty: row.try_get("max_stock_qty")?,
        planning_time_fence_days: count("planning_time_fence_days")?,
        reschedule_in_dampener_days: count("reschedule_in_dampener_days")?,
        reschedule_out_dampener_days: count("reschedule_out_dampener_days")?,
        forecast_consume_back_days: count("forecast_consume_back_days")?,
        forecast_consume_fwd_days: count("forecast_consume_fwd_days")?,
    })
}

async fn sources(db: &mut PgConnection, timezone: &str) -> Result<Vec<ItemSource>, Error> {
    // Section 4.1 interprets a BOM per stock unit of the selected parent.
    // Its stock UOM's conversion_rate is the denominator (base units per
    // stock unit). Different items can share the same BOM and revision.
    // Non-inventory parents, including nonstock phantoms, have no stock
    // UOM. Their production unit is the family base unit, with rate 1.
    let rows = sqlx::query(
        "SELECT s.id, s.item_id, s.site_location_id, s.source_type, s.priority, s.vendor_id, s.active,
                c.id AS vendor_calendar_id, s.bom_id, s.src_site_location_id,
                CASE WHEN s.source_type = 'make' AND i.stock_uom_id IS NULL THEN 1
                     ELSE stock.conversion_rate END AS parent_stock_rate,
                (s.effective_at AT TIME ZONE $1::text)::date AS effective_date,
                (s.expiration_at AT TIME ZONE $1::text)::date AS expiration_date,
                s.lead_time_days, s.min_order_qty, s.max_order_qty, s.order_multiple,
                y.whole_units
         FROM item_source s JOIN item i ON i.id = s.item_id
         JOIN unit_of_measure_type y ON y.id = i.uom_type_id
         LEFT JOIN unit_of_measure stock ON s.source_type = 'make' AND stock.id = i.stock_uom_id
         LEFT JOIN vendor_calendar vc ON vc.vendor_id = s.vendor_id AND s.active
         LEFT JOIN calendar c ON c.id = vc.calendar_id AND c.active
         WHERE s.active OR EXISTS (
             SELECT 1 FROM mrp_firm_planned_order f
             WHERE f.status = 'firmed' AND f.item_source_id = s.id
         ) ORDER BY s.id",
    )
    .bind(timezone)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            let optional_key =
                |field: &'static str| row.try_get::<Option<Uuid>, _>(field).map(|id| id.map(key));
            let priority: i32 = row.try_get("priority")?;
            Ok(ItemSource {
                id: key(row.try_get("id")?),
                item_id: key(row.try_get("item_id")?),
                whole_units: row.try_get("whole_units")?,
                site_location_id: key(row.try_get("site_location_id")?),
                source_type: match row.try_get("source_type")? {
                    "buy" => SourceType::Buy,
                    "make" => SourceType::Make,
                    "transfer" => SourceType::Transfer,
                    other => return Err(error::unknown("source type", other)),
                },
                priority: u32::try_from(priority)
                    .map_err(|_| error::unknown("priority", priority))?,
                vendor_id: optional_key("vendor_id")?,
                vendor_calendar_id: optional_key("vendor_calendar_id")?,
                bom_id: optional_key("bom_id")?,
                bom_revision_id: None,
                parent_stock_rate: row.try_get("parent_stock_rate")?,
                src_site_location_id: optional_key("src_site_location_id")?,
                effective_date: row.try_get("effective_date")?,
                expiration_date: row.try_get("expiration_date")?,
                lead_time_days: days("lead_time_days", row.try_get("lead_time_days")?)?,
                lead_time_fixed_days: None,
                lead_time_per_unit_days: None,
                operation_ids: Vec::new(),
                operation_yields: Vec::new(),
                min_order_qty: row.try_get("min_order_qty")?,
                max_order_qty: row.try_get("max_order_qty")?,
                order_multiple: row.try_get("order_multiple")?,
                active: row.try_get("active")?,
            })
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct Candidate {
    source_id: Uuid,
    id: Uuid,
    bom_id: Uuid,
    site_location_id: Uuid,
    effective_date: Option<NaiveDate>,
    expiration_date: Option<NaiveDate>,
}

async fn candidates(
    db: &mut PgConnection,
    timezone: &str,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<BTreeMap<ExtKey, Vec<Candidate>>, Error> {
    let rows = sqlx::query_as::<_, Candidate>(
        "SELECT s.id AS source_id, r.id, r.bom_id, r.site_location_id,
                (r.effective_at AT TIME ZONE $1::text)::date AS effective_date,
                (r.expiration_at AT TIME ZONE $1::text)::date AS expiration_date
         FROM item_source s
         JOIN bom_item i ON i.bom_id = s.bom_id AND i.item_id = s.item_id
         JOIN bom_site b ON b.bom_id = s.bom_id AND b.site_location_id = s.site_location_id
         JOIN bom_revision r ON r.bom_id = b.bom_id AND r.site_location_id = b.site_location_id
         JOIN bom_revision_status rs ON rs.id = r.status_id
         WHERE s.active AND s.source_type = 'make' AND b.active AND rs.code = 'active'
           AND (s.expiration_at IS NULL OR (s.expiration_at AT TIME ZONE $1::text)::date >= $2)
           AND (s.effective_at IS NULL OR (s.effective_at AT TIME ZONE $1::text)::date <= $3)
           AND (s.bom_revision_id IS NULL OR s.bom_revision_id = r.id)
           AND (r.expiration_at IS NULL OR (r.expiration_at AT TIME ZONE $1::text)::date >= $2)
         ORDER BY s.id, r.id",
    )
    .bind(timezone)
    .bind(start)
    .bind(end)
    .fetch_all(db)
    .await?;
    let mut by_source = BTreeMap::<_, Vec<_>>::new();
    for candidate in rows {
        by_source
            .entry(key(candidate.source_id))
            .or_default()
            .push(candidate);
    }
    Ok(by_source)
}

// The query excludes revisions expired before Day 0. A second revision
// intersecting even one day makes an unpinned selection ambiguous.
fn select(rows: &[Candidate], start: NaiveDate, end: NaiveDate) -> Option<&Candidate> {
    let mut intersecting = rows
        .iter()
        .filter(|r| r.effective_date.is_none_or(|date| date <= end));
    let revision = intersecting.next()?;
    if intersecting.next().is_some()
        || revision.effective_date.is_some_and(|date| date > start)
        || revision.expiration_date.is_some_and(|date| date < end)
    {
        return None;
    }
    Some(revision)
}

pub(super) async fn load_routes(
    db: &mut PgConnection,
    timezone: &str,
    snapshot: &mut PlanningSnapshot,
    combine_days: Option<u32>,
    mut editing: Option<&mut super::catalog::Faults>,
    keep_operations: bool,
) -> Result<Vec<Uuid>, Error> {
    let start = snapshot.snapshot_date;
    // The caller can ask for a longer range than the routes need.
    let read_through = snapshot.calc_horizon_date;
    let mut pending = sources(db, timezone).await?;
    if let Some(days) = combine_days {
        mrp_core::pooling::pool_made_items(&mut snapshot.policies, &pending, days);
    }
    let gaps = mrp_core::horizon::gaps(snapshot, &pending);
    let mut unresolved = Vec::new();
    let mut by_source = BTreeMap::new();
    let mut loaded = BTreeSet::new();
    // A longer lead can bring another source into the calculation interval.
    loop {
        let end = snapshot.calc_horizon_date;
        let entering: Vec<_> = pending
            .extract_if(.., |s| mrp_core::horizon::enters(s, start, end))
            .collect();
        if entering.is_empty() {
            break;
        }
        if entering.iter().any(|s| s.source_type == SourceType::Make) {
            by_source = candidates(db, timezone, start, end).await?;
        }
        let mut revisions = BTreeMap::new();
        for mut source in entering {
            if source.source_type == SourceType::Make {
                let Some(r) = by_source
                    .get(&source.id)
                    .and_then(|rows| select(rows, start, end))
                else {
                    // Keep unresolved routes for validation without following their edges.
                    unresolved.push(source);
                    continue;
                };
                source.bom_revision_id = Some(key(r.id));
                if loaded.insert(r.id) {
                    revisions.insert(
                        r.id,
                        BomRevisionDef {
                            id: key(r.id),
                            bom_id: key(r.bom_id),
                            site_location_id: key(r.site_location_id),
                            components: Vec::new(),
                        },
                    );
                }
            }
            snapshot.sources.push(source);
        }
        if !revisions.is_empty() {
            load_components(db, &mut revisions, editing.is_some()).await?;
            snapshot.boms.extend(revisions.into_values());
        }
        let end = horizon::calculate(snapshot, &gaps, editing.as_deref_mut())?;
        snapshot.calc_horizon_date = end.max(read_through);
    }
    snapshot.sources.extend(unresolved);
    snapshot.sources.extend(pending);
    snapshot.sources.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    snapshot.boms.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    let mut selected = BTreeMap::new();
    for source in &mut snapshot.sources {
        source.bom_revision_id = by_source
            .get(&source.id)
            .and_then(|rows| select(rows, start, snapshot.calc_horizon_date))
            .map(|r| {
                let id = key(r.id);
                selected.insert(id.clone(), r.id);
                id
            });
    }
    let settings: BTreeSet<_> = {
        let save = component_settings(snapshot);
        snapshot
            .boms
            .iter()
            .filter(|bom| bom.components.iter().any(|line| save(bom, line)))
            .map(|bom| bom.id.clone())
            .collect()
    };
    load_yields(
        db,
        &mut snapshot.sources,
        selected.values().copied().collect(),
        &settings,
        keep_operations,
    )
    .await?;
    snapshot.boms.retain(|r| selected.contains_key(&r.id));
    Ok(selected.into_values().collect())
}

// Ordinary routes need no operation IDs unless they have a loss.
pub(crate) fn component_settings(
    snapshot: &PlanningSnapshot,
) -> impl Fn(&BomRevisionDef, &BomComponentLine) -> bool {
    let kits: BTreeSet<_> = snapshot
        .policies
        .iter()
        .filter(|p| p.phantom)
        .map(|p| (&p.item_id, &p.site_location_id))
        .collect();
    let kit_routes: BTreeSet<_> = snapshot
        .sources
        .iter()
        .filter(|s| kits.contains(&(&s.item_id, &s.site_location_id)))
        .filter_map(|s| s.bom_revision_id.as_ref())
        .collect();
    move |bom, line| {
        line.variable_consumption
            || line.component_yield_pct != Decimal::ONE_HUNDRED
            || kit_routes.contains(&bom.id)
            || kits.contains(&(&line.component_item_id, &bom.site_location_id))
    }
}

async fn load_yields(
    db: &mut PgConnection,
    sources: &mut [ItemSource],
    ids: Vec<Uuid>,
    settings: &BTreeSet<ExtKey>,
    keep_operations: bool,
) -> Result<(), Error> {
    // Unrated operations also affect the units of later steps.
    let routes = sqlx::query_as::<_, (Uuid, Vec<Decimal>, Vec<Uuid>)>(
        "SELECT o.bom_revision_id, array_agg(o.operation_yield_pct ORDER BY o.line_number),array_agg(o.id ORDER BY o.line_number)
         FROM bom_operation o JOIN bom_operation_status s ON s.id=o.status_id
         WHERE s.code='active' AND o.bom_revision_id=ANY($1)
         GROUP BY o.bom_revision_id",
    )
    .bind(ids)
    .fetch_all(&mut *db)
    .await?;
    let routes: BTreeMap<_, _> = routes
        .into_iter()
        .map(|(id, steps, ids)| {
            (
                key(id),
                (steps, ids.into_iter().map(key).collect::<Vec<_>>()),
            )
        })
        .collect();
    for source in sources {
        if let Some(id) = &source.bom_revision_id
            && let Some((steps, ids)) = routes.get(id)
        {
            if steps.iter().any(|p| *p < Decimal::ONE_HUNDRED) {
                source.operation_yields.clone_from(steps);
            } else if !keep_operations && !settings.contains(id) {
                continue;
            }
            // A simulation policy can change even a route with no stored loss.
            source.operation_ids.clone_from(ids);
        }
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(super) struct Operation {
    operation_yield_pct: Decimal,
    id: Uuid,
    bom_revision_id: Uuid,
    #[sqlx(flatten)]
    duration: duration::Operation,
}

// Adds the durations of all operations of one fully rated revision.
fn estimate(
    operations: &[Operation],
    seconds: &BTreeMap<Uuid, Decimal>,
) -> Result<(Decimal, Decimal), Error> {
    let (mut fixed, mut per_unit) = (Decimal::ZERO, Decimal::ZERO);
    let mut pct = Decimal::ONE_HUNDRED;
    for op in operations {
        let timing = op.duration.timing(seconds)?;
        // Divide by seconds per site day without rounding the daily capacity.
        let overflow = || op.duration.invalid("duration out of range");
        fixed = timing
            .setup
            .checked_mul(timing.workdays)
            .and_then(|n| n.checked_div(timing.weekly_seconds))
            .and_then(|d| fixed.checked_add(d))
            .ok_or_else(overflow)?;
        let weighted = Decimal::from(36) * pct;
        per_unit = weighted
            .checked_mul(timing.workdays)
            .and_then(|n| n.checked_div(timing.rate.checked_mul(timing.weekly_seconds)?))
            .and_then(|d| per_unit.checked_add(d))
            .ok_or_else(overflow)?;
        pct = mrp_core::qty::combined_yield(pct, op.operation_yield_pct);
    }
    Ok((fixed, per_unit))
}

/// Collects the errors that a run would report for the routes.
///
/// Supply the hours of the work centers and the replenishing revisions when
/// capacity planning is on. Such a run needs no shifts for the estimate.
pub(super) async fn operation_faults(
    db: &mut PgConnection,
    rows: &[Operation],
    capacity: Option<(&CapacityInput, &BTreeSet<ExtKey>)>,
    faults: &mut Vec<super::CatalogFault>,
) -> Result<(), Error> {
    let seconds = duration::weekly_seconds(db, rows.iter().map(|o| &o.duration)).await?;
    for operations in rows.chunk_by(|a, b| a.bom_revision_id == b.bom_revision_id) {
        let before = faults.len();
        for op in operations {
            for (rule, error) in op.duration.faults(&seconds, capacity.is_none()) {
                faults.push(super::CatalogFault::new("operation", op.id, rule, error));
            }
        }
        let estimated = operations.iter().all(|op| op.duration.has_shifts(&seconds));
        if faults.len() == before
            && estimated
            && let Err(error) = estimate(operations, &seconds)
        {
            let revision = operations[0].bom_revision_id;
            faults.push(super::CatalogFault::new("revision", revision, "", error));
        }
        if let Some((input, replenishing)) = capacity {
            for op in operations {
                if let Some(center) = op.route_center(replenishing)
                    && let Err(error) = super::capacity::check_center(input, &key(center))
                {
                    faults.push(super::CatalogFault {
                        subject: format!("operation {}", op.duration.number),
                        ..super::CatalogFault::new("operation", op.id, "hours", error)
                    });
                }
            }
        }
    }
    Ok(())
}

impl Operation {
    pub(super) fn number(&self) -> &str {
        &self.duration.number
    }

    pub(super) fn revision(&self) -> Uuid {
        self.bom_revision_id
    }

    pub(super) fn same_revision(&self, other: &Self) -> bool {
        self.bom_revision_id == other.bom_revision_id
    }

    /// Timing for the placement of a lot, if the route and its center allow one.
    pub(super) fn capacity(
        &self,
        input: &CapacityInput,
        replenishing: &BTreeSet<ExtKey>,
    ) -> Option<CapacityOperation> {
        let work_center_id = key(self.route_center(replenishing)?);
        super::capacity::check_center(input, &work_center_id).ok()?;
        let (setup_s, run_rate) = self.duration.setup_and_rate().ok()?;
        Some(CapacityOperation {
            bom_operation_id: key(self.id),
            work_center_id,
            setup_s,
            run_rate,
        })
    }

    pub(super) fn route_center(&self, revisions: &BTreeSet<ExtKey>) -> Option<Uuid> {
        revisions
            .contains(&key(self.bom_revision_id))
            .then_some(self.duration.work_center_id)
    }
}

pub(super) async fn operations(
    db: &mut PgConnection,
    revisions: Vec<Uuid>,
) -> Result<Vec<Operation>, Error> {
    if revisions.is_empty() {
        return Ok(Vec::new());
    }
    // Keep invalid rows even when a missing rate rules out an estimate.
    // Return NULL for invalid numbers so sqlx never decodes nonfinite decimals.
    Ok(sqlx::query_as::<_, Operation>(
        "WITH operations AS (
             SELECT o.id, o.bom_revision_id, o.operation_yield_pct, o.line_number, o.number, o.work_center_id,
                    o.run_rate IS NOT NULL AS has_rate,
                    CASE WHEN o.run_rate > 0 AND o.run_rate < 'Infinity' THEN o.run_rate END AS rate,
                    CASE WHEN o.setup_time IS NULL THEN 0
                         WHEN o.setup_time >= 0 AND o.setup_time < 'Infinity' THEN o.setup_time END AS setup,
                    bool_and(o.run_rate IS NOT NULL) OVER (PARTITION BY o.bom_revision_id) AS rated
             FROM bom_operation o JOIN bom_operation_status s ON s.id = o.status_id
             WHERE o.bom_revision_id = ANY($1) AND s.code = 'active'
         )
         -- Only edit checks meet a site without a calendar. Runs have already stopped.
         SELECT o.id, o.bom_revision_id, o.operation_yield_pct, o.number, o.work_center_id,
                coalesce(c.workday_mask, 127::smallint) AS workday_mask, o.rate, o.setup
         FROM operations o JOIN bom_revision r ON r.id = o.bom_revision_id
         LEFT JOIN location_calendar lc ON lc.site_location_id = r.site_location_id
         LEFT JOIN calendar c ON c.id = lc.calendar_id AND c.active
         WHERE o.rated OR (o.has_rate AND o.rate IS NULL) OR o.setup IS NULL
         ORDER BY o.bom_revision_id, o.line_number",
    )
    .bind(revisions)
    .fetch_all(db)
    .await?)
}

pub(super) async fn load_durations(
    db: &mut PgConnection,
    mut rows: Vec<Operation>,
    replenishing: &BTreeSet<ExtKey>,
    snapshot: &mut PlanningSnapshot,
) -> Result<(), Error> {
    let seconds = duration::weekly_seconds(db, rows.iter().map(|o| &o.duration)).await?;
    if let Some(input) = &mut snapshot.capacity {
        // A resource can have working time even when the center has no
        // regular shifts for the legacy estimate. Keep its operation rates
        // and fall back to the source lead for the entire revision.
        let mut fixed_lead = BTreeSet::new();
        for op in &rows {
            let (setup_s, run_rate) = op.duration.setup_and_rate()?;
            if !op.duration.has_shifts(&seconds) {
                fixed_lead.insert(op.bom_revision_id);
            }
            let Some(center) = op.route_center(replenishing) else {
                continue;
            };
            let work_center_id = key(center);
            if !input.work_centers.contains_key(&work_center_id) {
                let number =
                    sqlx::query_scalar::<_, String>("SELECT number FROM work_center WHERE id=$1")
                        .bind(center)
                        .fetch_optional(&mut *db)
                        .await?;
                let center = match number {
                    Some(number) => format!("{number} ({center})"),
                    None => center.to_string(),
                };
                return Err(error::unknown(
                    "work center",
                    format!("{center} for operation {} ({})", op.duration.number, op.id),
                ));
            }
            input
                .routes
                .entry(key(op.bom_revision_id))
                .or_default()
                .push(CapacityOperation {
                    bom_operation_id: key(op.id),
                    work_center_id,
                    setup_s,
                    run_rate,
                });
        }
        rows.retain(|op| !fixed_lead.contains(&op.bom_revision_id));
    }
    let mut estimates = BTreeMap::new();
    for operations in rows.chunk_by(|a, b| a.bom_revision_id == b.bom_revision_id) {
        let revision = key(operations[0].bom_revision_id);
        estimates.insert(revision, estimate(operations, &seconds)?);
    }
    for source in &mut snapshot.sources {
        if let Some(id) = &source.bom_revision_id
            && let Some(&(fixed, per_unit)) = estimates.get(id)
        {
            source.lead_time_fixed_days = Some(fixed);
            source.lead_time_per_unit_days = Some(per_unit);
        }
    }
    Ok(())
}

async fn load_components(
    db: &mut PgConnection,
    revisions: &mut BTreeMap<Uuid, BomRevisionDef>,
    editing: bool,
) -> Result<(), Error> {
    // quantity_per_unit stays in line units per parent stock unit. The
    // line UOM's conversion_rate supplies comp_rate (base units per line
    // unit). Core multiplies before dividing and applies scrap exactly once.
    // Keep the edge in the edit graph even for a broken component. Zero fails
    // the core positivity checks if the edit uses this revision. Runs still
    // report missing values during extraction.
    let rows = sqlx::query(
        "SELECT o.bom_revision_id, l.id, l.number, l.item_id,
                coalesce(l.quantity_per_unit, $2) AS quantity_per_unit,
                l.variable_consumption, o.step, l.component_yield_pct, coalesce(u.conversion_rate, $2) AS conversion_rate
         FROM (SELECT op.id, op.bom_revision_id, op.line_number,
                      row_number() OVER (PARTITION BY op.bom_revision_id ORDER BY op.line_number) - 1 AS step
               FROM bom_operation op JOIN bom_operation_status st ON st.id = op.status_id
               WHERE st.code = 'active' AND op.bom_revision_id = ANY($1)) o
         JOIN bom_operation_line l ON l.bom_operation_id = o.id
         JOIN bom_operation_line_status ls ON ls.id = l.status_id
         JOIN bom_operation_line_type t ON t.id = l.type_id
         JOIN item i ON i.id = l.item_id
         LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
         WHERE t.code = 'input' AND ls.code = 'active'
         ORDER BY o.bom_revision_id, o.line_number, l.line_number, l.id",
    )
    .bind(revisions.keys().copied().collect::<Vec<_>>())
    .bind(editing.then_some(Decimal::ZERO))
    .fetch_all(db)
    .await?;
    for row in rows {
        let id: Uuid = row.try_get("bom_revision_id")?;
        let revision = revisions
            .get_mut(&id)
            .ok_or_else(|| error::unknown("revision", id))?;
        revision.components.push(BomComponentLine {
            durable_key: row.try_get("number")?,
            bom_operation_line_id: key(row.try_get("id")?),
            component_item_id: key(row.try_get("item_id")?),
            quantity_per_unit: row.try_get("quantity_per_unit")?,
            comp_rate: row
                .try_get::<Option<_>, _>("conversion_rate")?
                .ok_or_else(error::wrong_uom)?,
            operation_index: usize::try_from(row.try_get::<i64, _>("step")?)
                .map_err(|_| error::invalid_result("operation index"))?,
            variable_consumption: row.try_get("variable_consumption")?,
            component_yield_pct: row.try_get("component_yield_pct")?,
        });
    }
    Ok(())
}
