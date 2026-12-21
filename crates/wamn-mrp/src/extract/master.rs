//! Ordered catalog reads for the master-data portion of a snapshot.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{
    BomComponentLine, BomRevisionDef, CalendarDef, ExtKey, ItemPlanningPolicy, ItemSource,
    LotSizingRule, PlanningMethod, PlanningSnapshot, SafetyStockPolicy, SiteDef, SourceType,
};
use rust_decimal::Decimal;
use sqlx::{PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

use super::{horizon, key};
use crate::{Error, error};

pub(super) async fn sites(db: &mut PgConnection) -> Result<Vec<SiteDef>, Error> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid, Option<Uuid>)>(
        "SELECT l.id, l.subsidiary_id, c.id
         FROM location l LEFT JOIN location_calendar lc ON lc.site_location_id = l.id
         LEFT JOIN calendar c ON c.id = lc.calendar_id AND c.active
         WHERE l.site ORDER BY l.id",
    )
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|(site, owner, calendar)| {
            Ok(SiteDef {
                site_location_id: key(site),
                subsidiary_id: key(owner),
                calendar_id: key(calendar.ok_or_else(|| error::missing_calendar(site))?),
            })
        })
        .collect()
}

pub(super) async fn calendars(db: &mut PgConnection) -> Result<Vec<CalendarDef>, Error> {
    let rows = sqlx::query(
        "SELECT c.id, c.workday_mask, e.exception_date, e.working_day
         FROM calendar c LEFT JOIN calendar_exception e ON e.calendar_id = c.id
         WHERE c.active AND (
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
    Ok(calendars.into_values().collect())
}

fn days(field: &'static str, value: i32) -> Result<u32, Error> {
    u32::try_from(value).map_err(|_| error::unknown(field, value))
}

pub(super) async fn policies(db: &mut PgConnection) -> Result<Vec<ItemPlanningPolicy>, Error> {
    let rows = sqlx::query(
        "SELECT p.item_id, p.site_location_id, i.number AS item_number, l.number AS site_number,
                planning_method, phantom, pool_isolated,
                requires_engineering_def, gr_processing_days, lot_sizing_rule, fixed_order_qty,
                period_order_days, safety_stock_qty, safety_stock_policy, reorder_point_qty,
                max_stock_qty, planning_time_fence_days, reschedule_in_dampener_days,
                reschedule_out_dampener_days, forecast_consume_back_days, forecast_consume_fwd_days
         FROM item_planning_policy p
         JOIN item i ON i.id = p.item_id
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
        "SELECT s.id, s.item_id, s.site_location_id, s.source_type, s.vendor_id,
                c.id AS vendor_calendar_id, s.bom_id, s.src_site_location_id,
                CASE WHEN s.source_type = 'make' AND i.stock_uom_id IS NULL THEN 1
                     ELSE stock.conversion_rate END AS parent_stock_rate,
                (s.effective_at AT TIME ZONE $1::text)::date AS effective_date,
                (s.expiration_at AT TIME ZONE $1::text)::date AS expiration_date,
                s.lead_time_days, s.min_order_qty, s.max_order_qty, s.order_multiple
         FROM item_source s JOIN item i ON i.id = s.item_id
         LEFT JOIN unit_of_measure stock ON s.source_type = 'make' AND stock.id = i.stock_uom_id
         LEFT JOIN vendor_calendar vc ON vc.vendor_id = s.vendor_id
         LEFT JOIN calendar c ON c.id = vc.calendar_id AND c.active
         WHERE s.active ORDER BY s.id",
    )
    .bind(timezone)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            let optional_key =
                |field: &'static str| row.try_get::<Option<Uuid>, _>(field).map(|id| id.map(key));
            Ok(ItemSource {
                id: key(row.try_get("id")?),
                item_id: key(row.try_get("item_id")?),
                site_location_id: key(row.try_get("site_location_id")?),
                source_type: match row.try_get("source_type")? {
                    "buy" => SourceType::Buy,
                    "make" => SourceType::Make,
                    "transfer" => SourceType::Transfer,
                    other => return Err(error::unknown("source type", other)),
                },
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
                min_order_qty: row.try_get("min_order_qty")?,
                max_order_qty: row.try_get("max_order_qty")?,
                order_multiple: row.try_get("order_multiple")?,
                active: true,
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
           AND (s.bom_revision_id IS NULL OR s.bom_revision_id = r.id)
           AND (r.expiration_at IS NULL OR (r.expiration_at AT TIME ZONE $1::text)::date >= $2)
         ORDER BY s.id, r.id",
    )
    .bind(timezone)
    .bind(start)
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
) -> Result<(), Error> {
    let start = snapshot.snapshot_date;
    snapshot.sources = sources(db, timezone).await?;
    let candidates = candidates(db, timezone, start).await?;
    let mut revisions = BTreeMap::new();
    // Exclude revisions already ambiguous within the display horizon
    // before their components can introduce edges into the sourcing graph.
    for source in &mut snapshot.sources {
        if let Some(rows) = candidates.get(&source.id)
            && let Some(r) = select(rows, start, snapshot.display_horizon_date)
        {
            source.bom_revision_id = Some(key(r.id));
            revisions.entry(r.id).or_insert_with(|| BomRevisionDef {
                id: key(r.id),
                bom_id: key(r.bom_id),
                site_location_id: key(r.site_location_id),
                components: Vec::new(),
            });
        }
    }
    load_components(db, &mut revisions).await?;
    snapshot.boms = revisions.into_values().collect();

    // A legal route must already be effective on Day 0. Use those routes
    // provisionally to compute the horizon, then check the entire interval.
    // Keep unresolved sources for validation, but never follow their edges.
    let unresolved: Vec<_> = snapshot
        .sources
        .extract_if(.., |s| {
            s.effective_date.is_some_and(|date| date > start)
                || s.expiration_date.is_some_and(|date| date < start)
                || (s.source_type == SourceType::Make && s.bom_revision_id.is_none())
        })
        .collect();
    snapshot.calc_horizon_date = horizon::calculate(snapshot)?;
    if !unresolved.is_empty() {
        snapshot.sources.extend(unresolved);
        snapshot.sources.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    }
    let mut selected = BTreeMap::new();
    for source in &mut snapshot.sources {
        source.bom_revision_id = candidates
            .get(&source.id)
            .and_then(|rows| select(rows, start, snapshot.calc_horizon_date))
            .map(|r| {
                let id = key(r.id);
                selected.insert(id.clone(), r.id);
                id
            });
    }
    snapshot.boms.retain(|r| selected.contains_key(&r.id));
    if !selected.is_empty() {
        load_durations(db, selected.into_values().collect(), &mut snapshot.sources).await?;
    }
    Ok(())
}

// Count wall-clock seconds on a repeating week. Intersect the current and
// preceding week's shifts with [0, 604800) before merging all calendars.
async fn weekly_seconds(
    db: &mut PgConnection,
    centers: Vec<Uuid>,
) -> Result<BTreeMap<Uuid, Decimal>, Error> {
    let rows = sqlx::query_as::<_, (Uuid, Decimal)>(
        "WITH shifts AS (
             SELECT a.work_center_id,
                    w.weekday * 86400 + extract(epoch FROM w.start_time) AS start_s,
                    coalesce(w.duration_s, extract(epoch FROM w.end_time - w.start_time)
                             + (w.end_time <= w.start_time)::int * 86400) AS length_s
             FROM work_center_shift_calendar a
             JOIN shift_calendar c ON c.id = a.shift_calendar_id AND c.active
             LEFT JOIN shift_calendar_window w ON w.shift_calendar_id = c.id
             WHERE a.work_center_id = ANY($1)
         ), hours AS (
             SELECT work_center_id,
                    range_agg(numrange(start_s - delta, start_s + length_s - delta)
                              * numrange(0, 604800)) FILTER (WHERE start_s IS NOT NULL) AS spans
             FROM shifts CROSS JOIN (VALUES (0), (604800)) weeks(delta)
             GROUP BY work_center_id
         )
         SELECT work_center_id, coalesce(sum(upper(span) - lower(span)), 0)
         FROM hours LEFT JOIN LATERAL unnest(spans) span ON true
         GROUP BY work_center_id",
    )
    .bind(centers)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

#[derive(sqlx::FromRow)]
struct Operation {
    bom_revision_id: Uuid,
    number: String,
    work_center_id: Uuid,
    workday_mask: i16,
    rate: Option<Decimal>,
    setup: Option<Decimal>,
}

async fn load_durations(
    db: &mut PgConnection,
    revisions: Vec<Uuid>,
    sources: &mut [ItemSource],
) -> Result<(), Error> {
    // A missing rate disables the whole revision before any input checks.
    // Each selected revision belongs to the producing site of its sources.
    // Turn invalid numbers into NULL so even non-finite values can be
    // reported with the operation number before decimal conversion.
    let rows = sqlx::query_as::<_, Operation>(
        "WITH operations AS (
             SELECT o.bom_revision_id, o.line_number, o.number, o.work_center_id,
                    o.run_rate, coalesce(o.setup_time, 0) AS setup_time,
                    bool_and(o.run_rate IS NOT NULL) OVER (PARTITION BY o.bom_revision_id) AS rated
             FROM bom_operation o JOIN bom_operation_status s ON s.id = o.status_id
             WHERE o.bom_revision_id = ANY($1) AND s.code = 'active'
         )
         SELECT o.bom_revision_id, o.number, o.work_center_id, c.workday_mask,
                CASE WHEN o.run_rate > 0 AND o.run_rate < 'Infinity' THEN o.run_rate END AS rate,
                CASE WHEN o.setup_time >= 0 AND o.setup_time < 'Infinity' THEN o.setup_time END AS setup
         FROM operations o JOIN bom_revision r ON r.id = o.bom_revision_id
         JOIN location_calendar lc ON lc.site_location_id = r.site_location_id
         JOIN calendar c ON c.id = lc.calendar_id AND c.active
         WHERE o.rated ORDER BY o.bom_revision_id, o.line_number",
    )
    .bind(revisions)
    .fetch_all(&mut *db)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let centers: BTreeSet<_> = rows.iter().map(|o| o.work_center_id).collect();
    let seconds = weekly_seconds(db, centers.into_iter().collect()).await?;
    let mut estimates = BTreeMap::<_, (Decimal, Decimal)>::new();
    for op in rows {
        let invalid = |reason| error::invalid_duration(&op.number, op.work_center_id, reason);
        let rate = op.rate.ok_or_else(|| invalid("invalid run_rate"))?;
        let setup = op.setup.ok_or_else(|| invalid("invalid setup_time"))?;
        let &week = seconds
            .get(&op.work_center_id)
            .ok_or_else(|| invalid("no shift calendar"))?;
        if week.is_zero() {
            return Err(invalid("zero weekly seconds of work"));
        }
        let days = Decimal::from(op.workday_mask.count_ones());
        let revision = key(op.bom_revision_id);
        let (fixed, per_unit) = estimates.entry(revision).or_default();
        // Divide by seconds per site day without rounding the daily capacity.
        let overflow = || invalid("duration out of range");
        *fixed = setup
            .checked_mul(days)
            .and_then(|n| n.checked_div(week))
            .and_then(|d| fixed.checked_add(d))
            .ok_or_else(overflow)?;
        *per_unit = Decimal::from(3600)
            .checked_mul(days)
            .and_then(|n| n.checked_div(rate.checked_mul(week)?))
            .and_then(|d| per_unit.checked_add(d))
            .ok_or_else(overflow)?;
    }
    for source in sources {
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
) -> Result<(), Error> {
    // quantity_per_unit stays in line units per parent stock unit. The
    // line UOM's conversion_rate supplies comp_rate (base units per line
    // unit). Core multiplies before dividing and applies scrap exactly once.
    let rows = sqlx::query(
        "SELECT o.bom_revision_id, l.id, l.number, l.item_id, l.quantity_per_unit,
                l.scrap_allowance_rate, u.conversion_rate
         FROM bom_operation o
         JOIN bom_operation_status os ON os.id = o.status_id
         JOIN bom_operation_line l ON l.bom_operation_id = o.id
         JOIN bom_operation_line_status ls ON ls.id = l.status_id
         JOIN bom_operation_line_type t ON t.id = l.type_id
         JOIN item i ON i.id = l.item_id
         LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
         WHERE o.bom_revision_id = ANY($1) AND t.code = 'input'
           AND os.code = 'active' AND ls.code = 'active'
         ORDER BY o.bom_revision_id, o.line_number, l.line_number, l.id",
    )
    .bind(revisions.keys().copied().collect::<Vec<_>>())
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
            scrap_allowance_rate: row.try_get("scrap_allowance_rate")?,
        });
    }
    Ok(())
}
