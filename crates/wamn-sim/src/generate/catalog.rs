//! Reads what the generators need from the catalog.
//!
//! Run all queries of one generation in one repeatable read transaction.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use cost_core::standard_costs;
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;
use wamn_mrp::extract::{cost_input, cost_snapshot, open_weeks};

use super::factory::{Factory, WorkCenter};
use crate::{Error, start};

/// What the generated orders need from the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    /// Active customers in a stable order.
    pub customers: Vec<Customer>,
    /// Sites that can get orders.
    pub sites: Vec<SiteItems>,
}

/// An active customer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Customer {
    /// Key of the customer.
    pub id: ExtKey,
    /// Business number.
    pub number: String,
}

/// A site with the items that it can sell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteItems {
    /// Key of the location.
    pub id: ExtKey,
    /// Business number.
    pub number: String,
    /// Items sorted by number.
    pub items: Vec<SaleItem>,
    /// Working days in the order of time.
    pub working_days: Vec<NaiveDate>,
}

/// A site that can get orders.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Site {
    /// ID of the location.
    pub id: Uuid,
    /// Business number.
    pub number: String,
    /// Number of the owner.
    pub subsidiary: String,
    /// Number of the default demand pool.
    pub demand_pool: String,
    /// The planning time zone.
    pub timezone: String,
    /// Date that selects the BOMs, today without a request.
    pub start: NaiveDate,
}

/// An item that a site can sell.
///
/// It is active and planned, it is no phantom, and it has a make or transfer source with a
/// complete BOM on the start date. If it has whole units, its sales unit is a whole number
/// of base units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaleItem {
    /// Key of the item.
    pub id: ExtKey,
    /// Business number.
    pub number: String,
    /// Code of the sales unit, else of the stock unit.
    pub unit: String,
    /// Base units of one unit. Absent if MRP cannot read the number.
    pub rate: Option<Decimal>,
    /// Levels of its BOM, one for an item with purchased parts only.
    pub levels: u64,
    /// Whether a BOM of the site uses the item.
    pub is_part: bool,
}

/// Reads the site with this number, or all sites in the order of their numbers.
///
/// # Errors
///
/// Returns database failures.
pub async fn sites(
    db: &mut PgConnection,
    number: Option<&str>,
    start: Option<NaiveDate>,
) -> Result<Vec<Site>, sqlx::Error> {
    sqlx::query_as(
        "SELECT l.id, l.number, s.number AS subsidiary, p.number AS demand_pool, t.timezone,
                coalesce($2::date,(current_timestamp AT TIME ZONE t.timezone)::date) AS start
         FROM location l JOIN subsidiary s ON s.id=l.subsidiary_id
         CROSS JOIN system_setting t CROSS JOIN demand_pool p
         WHERE l.site AND ($1::text IS NULL OR l.number=$1) AND p.is_default
         ORDER BY l.number COLLATE \"C\"",
    )
    .bind(number)
    .bind(start)
    .fetch_all(db)
    .await
}

/// Reads all active customers in the order of their numbers.
///
/// # Errors
///
/// Returns database failures.
pub async fn customers(db: &mut PgConnection) -> Result<Vec<Customer>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT c.id, c.number FROM customer c JOIN customer_status s ON s.id=c.status_id
         WHERE s.code='active' ORDER BY c.number",
    )
    .fetch_all(db)
    .await?;
    let rows = rows.into_iter();
    Ok(rows
        .map(|(id, number)| Customer {
            id: key(id),
            number,
        })
        .collect())
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

/// Returns the key of each text. Equal texts have equal keys, also in another database.
///
/// # Errors
///
/// Returns database failures.
pub async fn keys(db: &mut PgConnection, texts: &[String]) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT md5(t.text)::uuid FROM unnest($1::text[]) WITH ORDINALITY t(text, n) ORDER BY t.n",
    )
    .bind(texts)
    .fetch_all(db)
    .await
}

/// A day on which a site works.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct WorkingDay {
    /// The date.
    pub day: NaiveDate,
    /// 15:00 of this day in the planning time zone.
    pub at: DateTime<Utc>,
}

/// Reads the working days of a site from `start` on.
///
/// # Errors
///
/// Returns database failures.
pub async fn working_days(
    db: &mut PgConnection,
    site: &Site,
    start: NaiveDate,
    days: i32,
) -> Result<Vec<WorkingDay>, sqlx::Error> {
    sqlx::query_as(
        "SELECT d.day, (d.day + time '15:00') AT TIME ZONE $4 AS at
         FROM location_calendar lc JOIN calendar c ON c.id=lc.calendar_id AND c.active
         CROSS JOIN (SELECT $2::date + n AS day FROM generate_series(0,$3::int-1) n) d
         LEFT JOIN calendar_exception e ON e.calendar_id=c.id AND e.exception_date=d.day
         WHERE lc.site_location_id=$1
           AND coalesce(e.working_day, c.workday_mask & (1 << (extract(isodow FROM d.day)::int-1)) <> 0)
         ORDER BY d.day",
    )
    .bind(site.id)
    .bind(start)
    .bind(days)
    .bind(&site.timezone)
    .fetch_all(db)
    .await
}

/// Names an item at a site.
type Key = (Uuid, String);

#[derive(Default)]
struct Part {
    // Each parent with the levels that it adds: one for a BOM, none for a transfer.
    parents: Vec<(Key, u64)>,
    is_input: bool,
    remaining: usize,
    levels: u64,
    sale: Option<(Uuid, String, Option<Decimal>)>,
}

#[derive(sqlx::FromRow)]
struct Route {
    site: Uuid,
    item: Uuid,
    number: String,
    // Absent for an item that nobody can sell.
    unit: Option<String>,
    // A text, because the number can have more digits than a Decimal.
    rate: Option<String>,
    // The site that sends the item, or None when this site makes it.
    origin: Option<Uuid>,
    child: Option<String>,
    is_input: bool,
}

/// Reads the items that each site can sell, by the ID of the site and sorted by number.
///
/// # Errors
///
/// Returns database failures.
pub async fn sale_items(
    db: &mut PgConnection,
    timezone: &str,
    start: NaiveDate,
) -> Result<BTreeMap<Uuid, Vec<SaleItem>>, sqlx::Error> {
    // As in MRP, a make source must resolve to exactly one revision.
    // Check the BOM on start_date before applying any sales delays.
    // A site BOM can use an item even when its parent has no active source.
    // Read every site because a transferred item takes its levels from its origin.
    // Any make source in effect hides the transfers, even one without a usable
    // revision. MRP rejects such a route, so the item cannot qualify.
    // The generated quantities are whole numbers of the sales unit. So an item with whole
    // units cannot have half a unit as its sales unit.
    let rows = sqlx::query_as::<_, Route>(
        "WITH revisions AS (
            SELECT r.id, r.bom_id, r.site_location_id
            FROM bom_revision r
            JOIN bom_revision_status rs ON rs.id=r.status_id AND rs.code='active'
            JOIN bom b ON b.id=r.bom_id
            JOIN bom_status bs ON bs.id=b.status_id AND bs.code='active'
            JOIN bom_site a ON a.bom_id=r.bom_id AND a.site_location_id=r.site_location_id
            WHERE a.active
              AND (r.effective_at IS NULL OR (r.effective_at AT TIME ZONE $1)::date <= $2)
              AND (r.expiration_at IS NULL OR (r.expiration_at AT TIME ZONE $1)::date >= $2)
         ), sources AS (
            SELECT * FROM item_source
            WHERE active
              AND (effective_at IS NULL OR (effective_at AT TIME ZONE $1)::date <= $2)
              AND (expiration_at IS NULL OR (expiration_at AT TIME ZONE $1)::date >= $2)
         ), made AS (
            SELECT s.site_location_id, s.item_id, r.id AS revision,
                   count(*) OVER (PARTITION BY s.id) AS matches
            FROM sources s
            JOIN bom_item bi ON bi.bom_id=s.bom_id AND bi.item_id=s.item_id
            JOIN revisions r ON r.bom_id=s.bom_id AND r.site_location_id=s.site_location_id
            WHERE s.source_type='make'
              AND (s.bom_revision_id IS NULL OR s.bom_revision_id=r.id)
         ), routes AS (
            SELECT site_location_id, item_id, revision, NULL::uuid AS origin
            FROM made WHERE matches=1
            UNION ALL
            SELECT s.site_location_id, s.item_id, NULL, s.src_site_location_id
            FROM sources s
            WHERE s.source_type='transfer' AND NOT EXISTS (
                SELECT FROM sources m WHERE m.source_type='make'
                  AND (m.site_location_id,m.item_id)=(s.site_location_id,s.item_id))
         ), inputs AS (
            SELECT o.bom_revision_id, r.site_location_id, child.number
            FROM bom_operation o
            JOIN revisions r ON r.id=o.bom_revision_id
            JOIN bom_operation_status os ON os.id=o.status_id AND os.code='active'
            JOIN bom_operation_line l ON l.bom_operation_id=o.id
            JOIN bom_operation_line_status ls ON ls.id=l.status_id AND ls.code='active'
            JOIN bom_operation_line_type t ON t.id=l.type_id AND t.code='input'
            JOIN item child ON child.id=l.item_id
         )
         SELECT r.site_location_id AS site, i.id AS item, i.number,
                CASE WHEN st.code='active' AND NOT p.phantom AND p.planning_method <> 'none'
                      AND NOT (y.whole_units AND mod(u.conversion_rate, 1) <> 0)
                     THEN u.code END AS unit,
                trim_scale(u.conversion_rate)::text AS rate,
                r.origin, inputs.number AS child,
                (r.site_location_id,i.number) IN (SELECT site_location_id,number FROM inputs) AS is_input
         FROM routes r
         JOIN item i ON i.id=r.item_id
         JOIN item_status st ON st.id=i.status_id
         JOIN unit_of_measure_type y ON y.id=i.uom_type_id
         LEFT JOIN item_planning_policy p ON p.site_location_id=r.site_location_id AND p.item_id=i.id
         LEFT JOIN unit_of_measure u ON u.id=coalesce(i.sales_uom_id,i.stock_uom_id)
         LEFT JOIN inputs ON inputs.bom_revision_id=r.revision",
    )
    .bind(timezone)
    .bind(start)
    .fetch_all(db)
    .await?;

    // The map gives a stable order by item number.
    let mut parts = BTreeMap::<Key, Part>::new();
    for row in rows {
        let key = (row.site, row.number);
        let part = parts.entry(key.clone()).or_default();
        part.sale = row
            .unit
            .zip(row.rate)
            .map(|(unit, rate)| (row.item, unit, Decimal::from_str_exact(&rate).ok()));
        part.is_input = row.is_input;
        // The item itself counts as a level where it is made.
        let (step, input) = match row.origin {
            Some(origin) => (0, Some((origin, key.1.clone()))),
            None => (1, row.child.map(|child| (row.site, child))),
        };
        part.levels = step;
        if let Some(input) = input {
            part.remaining += 1;
            parts.entry(input).or_default().parents.push((key, step));
        }
    }
    // Resolve each item once, from leaves to parents. Cycles and their
    // ancestors keep unresolved inputs and cannot qualify.
    let mut ready: Vec<_> = parts
        .iter()
        .filter(|(_, p)| p.remaining == 0)
        .map(|(key, _)| key.clone())
        .collect();
    while let Some(key) = ready.pop() {
        let levels = parts[&key].levels;
        for (parent, step) in parts[&key].parents.clone() {
            let Some(part) = parts.get_mut(&parent) else {
                unreachable!("Every parent has a source")
            };
            part.levels = part.levels.max(levels + step);
            part.remaining -= 1;
            if part.remaining == 0 {
                ready.push(parent);
            }
        }
    }
    let mut sites = BTreeMap::<_, Vec<_>>::new();
    for ((site, number), part) in parts {
        if part.remaining == 0
            && let Some((id, unit, rate)) = part.sale
        {
            sites.entry(site).or_default().push(SaleItem {
                id: key(id),
                number,
                unit,
                rate,
                levels: part.levels,
                is_part: part.is_input,
            });
        }
    }
    Ok(sites)
}

/// Reads the customers, the sites and their items for the orders of a run.
///
/// Give the number of a site or nothing for all sites, the start date of the run and the
/// [days of all parts](super::orders::SalesDates::range). A site without an item for a sale
/// is in the catalog without items. An unknown number gives a catalog without a site.
/// An item is not in the catalog if MRP cannot read the rate of its sales unit.
///
/// # Errors
///
/// Returns database failures.
pub async fn read(
    db: &mut PgConnection,
    site: Option<&str>,
    start: NaiveDate,
    (first, days): (NaiveDate, u32),
) -> Result<Catalog, sqlx::Error> {
    let customers = customers(db).await?;
    let sites = sites(db, site, Some(start)).await?;
    let mut items = match sites.first() {
        Some(site) => sale_items(db, &site.timezone, start).await?,
        None => BTreeMap::new(),
    };
    let days = i32::try_from(days).unwrap_or(i32::MAX);
    let mut found = Vec::with_capacity(sites.len());
    for site in sites {
        let mut items = items.remove(&site.id).unwrap_or_default();
        items.retain(|item| item.rate.is_some());
        let working = if items.is_empty() {
            Vec::new()
        } else {
            working_days(db, &site, first, days).await?
        };
        found.push(SiteItems {
            id: key(site.id),
            number: site.number,
            items,
            working_days: working.into_iter().map(|row| row.day).collect(),
        });
    }
    Ok(Catalog {
        customers,
        sites: found,
    })
}

/// Reads the parts, the operations and the work centers of all items.
///
/// The sources and the BOMs are those of the days from `from` through `through`.
///
/// # Errors
///
/// Returns [unsupported data](Error::is_unsupported_data) with the problems of the costs, the
/// errors of the sourcing graph and database failures.
pub async fn factory(
    db: &mut PgConnection,
    timezone: &str,
    from: NaiveDate,
    through: NaiveDate,
) -> Result<Factory, Error> {
    let snapshot = cost_snapshot(db, timezone, from, through).await?;
    let input = cost_input(db, &snapshot).await?;
    let costs = match standard_costs(&snapshot, &input) {
        Ok(costs) => costs,
        Err(errors) => return Err(start::cost_faults(db, &errors, (from, through)).await?),
    };
    let centers = work_centers(db).await?;
    Ok(Factory::new(&snapshot, &costs, &input.names, centers)?)
}

/// Reads all work centers with their open time.
///
/// # Errors
///
/// Returns database failures.
pub async fn work_centers(db: &mut PgConnection) -> Result<Vec<WorkCenter>, Error> {
    let weeks = open_weeks(db).await?;
    let rows = sqlx::query_as::<_, (Uuid, String, String, String)>(
        "SELECT w.id, w.number, w.name, l.number FROM work_center w
         JOIN location l ON l.id=w.site_location_id ORDER BY w.id",
    )
    .fetch_all(db)
    .await?;
    let rows = rows.into_iter().map(|(id, number, name, site)| {
        let id = key(id);
        WorkCenter {
            week_s: weeks.get(&id).copied().unwrap_or(0),
            id,
            number,
            name,
            site,
        }
    });
    Ok(rows.collect())
}
