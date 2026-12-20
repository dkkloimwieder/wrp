//! Database fixtures using the same signed day offsets as mrp-core.
//! Inventory IDs use `prefix-label` and must fit 64 visible ASCII characters.
#![expect(
    dead_code,
    reason = "Each integration test binary uses a different subset of the fixture."
)]

pub mod allocation;
pub mod manufacturing;
mod orders;
pub mod planning;

use chrono::{DateTime, Utc};
use mrp_core::fixture::day;
use sqlx::{PgPool, Result};
use uuid::Uuid;

/// Returns midnight UTC on the given planning day.
pub fn at(offset: i32) -> DateTime<Utc> {
    day(offset).and_time(chrono::NaiveTime::MIN).and_utc()
}

/// Returns the snapshot instant at the start of Day 0.
pub fn snapshot_at() -> DateTime<Utc> {
    at(0)
}

/// A site and its local defaults.
#[derive(Debug, Clone, Copy)]
pub struct Site {
    /// The site location.
    pub id: Uuid,
    /// The owner of the site.
    pub subsidiary: Uuid,
    /// The site working calendar.
    pub calendar: Uuid,
    /// The nettable stock location.
    pub bin: Uuid,
    /// The non-nettable stock location.
    pub inspection: Uuid,
    /// The work center for BOM and order operations.
    pub work_center: Uuid,
}

/// Clone the fixture to override defaults for a subset of rows in the same database.
#[derive(Debug, Clone)]
pub struct Fixture {
    /// The test database.
    pub pool: PgPool,
    prefix: String,
    /// The site for local rows and inbound transfers.
    pub site: Site,
    /// The unit for new items and quantities, initially the base unit.
    pub uom: Uuid,
    /// A case of twelve base units.
    pub case: Uuid,
    /// The supplier for buy sources and purchase orders.
    pub vendor: Uuid,
    /// The customer for sales orders.
    pub customer: Uuid,
    /// The pool for stock, order quantities and locks, initially common.
    pub demand_pool: Uuid,
    /// The status code for order headers, lines and releases.
    pub order_status: &'static str,
    /// The work order operation status, independent of the header.
    pub operation_status: &'static str,
}

impl Fixture {
    /// Creates one site working every day and the default trading partners and units.
    pub async fn new(pool: PgPool) -> Result<Self> {
        Self::named(pool, "test").await
    }

    /// Prefixes all business numbers and codes so scenarios can share a database.
    pub async fn named(pool: PgPool, prefix: &str) -> Result<Self> {
        let subsidiary = insert_subsidiary(&pool, &format!("{prefix}-sub")).await?;
        let site = insert_site(&pool, &format!("{prefix}-site"), subsidiary, 127).await?;
        let (uom, case) = insert_units(&pool, &format!("{prefix}-units")).await?;
        let vendor = insert_vendor(&pool, &format!("{prefix}-vendor")).await?;
        let customer = insert_customer(&pool, &format!("{prefix}-customer")).await?;
        let demand_pool = sqlx::query_scalar("SELECT default_demand_pool_id()")
            .fetch_one(&pool)
            .await?;
        Ok(Self {
            pool,
            prefix: prefix.to_owned(),
            site,
            uom,
            case,
            vendor,
            customer,
            demand_pool,
            order_status: "open",
            operation_status: "open",
        })
    }

    fn number(&self, label: &str) -> String {
        format!("{}-{label}", self.prefix)
    }

    /// Creates another transactional subsidiary.
    pub async fn subsidiary(&self, label: &str) -> Result<Uuid> {
        insert_subsidiary(&self.pool, &self.number(label)).await
    }

    /// Creates a site with its own calendar, bin, inspection location and work center.
    pub async fn site(&self, label: &str, subsidiary: Uuid, mask: i16) -> Result<Site> {
        insert_site(&self.pool, &self.number(label), subsidiary, mask).await
    }

    /// Creates a UTC calendar whose least significant bit represents Monday.
    pub async fn calendar(&self, label: &str, mask: i16) -> Result<Uuid> {
        insert_calendar(&self.pool, &self.number(label), mask).await
    }

    /// Creates a family and returns its base unit and case of twelve, in that order.
    pub async fn units(&self, label: &str) -> Result<(Uuid, Uuid)> {
        insert_units(&self.pool, &self.number(label)).await
    }

    /// Creates a vendor with an optional working calendar.
    pub async fn vendor(&self, label: &str, calendar: Option<Uuid>) -> Result<Uuid> {
        let id = insert_vendor(&self.pool, &self.number(label)).await?;
        if let Some(calendar) = calendar {
            sqlx::query("INSERT INTO vendor_calendar (vendor_id, calendar_id) VALUES ($1, $2)")
                .bind(id)
                .bind(calendar)
                .execute(&self.pool)
                .await?;
        }
        Ok(id)
    }

    /// Creates another customer.
    pub async fn customer(&self, label: &str) -> Result<Uuid> {
        insert_customer(&self.pool, &self.number(label)).await
    }

    /// Creates an active project demand pool.
    pub async fn project_pool(&self, label: &str) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO demand_pool (number, name, type_id, status_id)
             VALUES ($1, $1, (SELECT id FROM demand_pool_type WHERE code = 'project'),
                     (SELECT id FROM demand_pool_status WHERE code = 'active')) RETURNING id",
        )
        .bind(self.number(label))
        .fetch_one(&self.pool)
        .await
    }
}

async fn insert_subsidiary(pool: &PgPool, number: &str) -> Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO subsidiary (number, name, status_id)
         VALUES ($1, $1, (SELECT id FROM subsidiary_status WHERE code = 'active')) RETURNING id",
    )
    .bind(number)
    .fetch_one(pool)
    .await
}

async fn insert_calendar(pool: &PgPool, code: &str, mask: i16) -> Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO calendar (id, code, name, workday_mask)
         VALUES (uuidv7(), $1, $1, $2) RETURNING id",
    )
    .bind(code)
    .bind(mask)
    .fetch_one(pool)
    .await
}

async fn insert_site(pool: &PgPool, number: &str, subsidiary: Uuid, mask: i16) -> Result<Site> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO location
             (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
         VALUES ($1, $2, $3, (SELECT id FROM location_type WHERE code = 'site'), true, $1,
                 (SELECT id FROM location_status WHERE code = 'active'))",
    )
    .bind(id)
    .bind(subsidiary)
    .bind(number)
    .execute(pool)
    .await?;
    let calendar = insert_calendar(pool, &format!("{number}-calendar"), mask).await?;
    sqlx::query("INSERT INTO location_calendar (site_location_id, calendar_id) VALUES ($1, $2)")
        .bind(id)
        .bind(calendar)
        .execute(pool)
        .await?;
    let bin = insert_location(pool, id, "bin").await?;
    let inspection = insert_location(pool, id, "inspection").await?;
    let work_center = sqlx::query_scalar(
        "INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
         VALUES ($1, $2, $2, (SELECT id FROM work_center_type WHERE code = 'standard'),
                 (SELECT id FROM work_center_status WHERE code = 'active')) RETURNING id",
    )
    .bind(id)
    .bind(format!("{number}-center"))
    .fetch_one(pool)
    .await?;
    Ok(Site {
        id,
        subsidiary,
        calendar,
        bin,
        inspection,
        work_center,
    })
}

async fn insert_location(pool: &PgPool, site: Uuid, location_type: &str) -> Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO location
             (subsidiary_id, number, type_id, parent_location_id, site_location_id, status_id)
         SELECT subsidiary_id, number || '-' || $2, (SELECT id FROM location_type WHERE code = $2),
                id, id, (SELECT id FROM location_status WHERE code = 'active')
         FROM location WHERE id = $1 RETURNING id",
    )
    .bind(site)
    .bind(location_type)
    .fetch_one(pool)
    .await
}

async fn insert_units(pool: &PgPool, code: &str) -> Result<(Uuid, Uuid)> {
    let family: Uuid = sqlx::query_scalar(
        "INSERT INTO unit_of_measure_type (code, name) VALUES ($1, $1) RETURNING id",
    )
    .bind(code)
    .fetch_one(pool)
    .await?;
    let base = Uuid::now_v7();
    let case = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO unit_of_measure (id, uom_type_id, code, name, base, conversion_rate)
         VALUES ($1, $3, $4, $4, true, 1), ($2, $3, $5, $5, false, 12)",
    )
    .bind(base)
    .bind(case)
    .bind(family)
    .bind(format!("{code}-each"))
    .bind(format!("{code}-case"))
    .execute(pool)
    .await?;
    Ok((base, case))
}

async fn insert_vendor(pool: &PgPool, number: &str) -> Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO vendor (number, name, type_id, status_id)
         VALUES ($1, $1, (SELECT id FROM vendor_type WHERE code = 'standard'),
                 (SELECT id FROM vendor_status WHERE code = 'active')) RETURNING id",
    )
    .bind(number)
    .fetch_one(pool)
    .await
}

async fn insert_customer(pool: &PgPool, number: &str) -> Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO customer (number, name, type_id, status_id)
         VALUES ($1, $1, (SELECT id FROM customer_type WHERE code = 'standard'),
                 (SELECT id FROM customer_status WHERE code = 'active')) RETURNING id",
    )
    .bind(number)
    .fetch_one(pool)
    .await
}

/// Publishes a later admission with the same firming counter as the candidate.
pub async fn seed_later_publication(pool: &PgPool, candidate: Uuid) -> Result<Uuid> {
    // Phase 1 serializes authoritative admissions, so seed the later publication.
    sqlx::query_scalar(
        "WITH later AS (
             INSERT INTO mrp_run (id, admission_seq, base_firming_seq, status, engine_version,
                                  snapshot_at, calc_horizon_date, completed_at)
             SELECT uuidv7(), admission_seq + 1, base_firming_seq, 'published', engine_version,
                    snapshot_at, calc_horizon_date, now() FROM mrp_run WHERE id = $1
             RETURNING id, admission_seq
         )
         UPDATE mrp_planning_control SET authoritative_run_id = later.id,
                published_admission_seq = later.admission_seq, next_admission_seq = later.admission_seq
         FROM later WHERE singleton_key RETURNING later.id",
    )
    .bind(candidate)
    .fetch_one(pool)
    .await
}
