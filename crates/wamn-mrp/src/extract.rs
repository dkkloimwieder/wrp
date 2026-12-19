//! Read a consistent planning snapshot from the operational catalog.

mod horizon;
mod master;
mod stock;
mod work_orders;

use chrono::{DateTime, Days, NaiveDate, Utc};
use mrp_core::{ExtKey, PlanningSnapshot};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{Error, error};

/// Parameters shared by every loader in one extraction.
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    /// Caller-supplied instant defining Day 0 and allocation expiry.
    pub snapshot_at: DateTime<Utc>,
    /// PostgreSQL timezone used for all planning dates.
    pub timezone: String,
    /// Calendar days from Day 0 to the display horizon.
    pub display_horizon_days: u32,
    /// Owner of the sites in a scoped simulation, or None for all subsidiaries.
    pub scope_subsidiary_id: Option<Uuid>,
    /// Forecast scenario selected for the run.
    pub forecast_scenario: String,
}

impl ExtractOptions {
    /// Starts a consolidated baseline run with a 180-day display horizon in UTC.
    pub fn new(snapshot_at: DateTime<Utc>) -> Self {
        Self {
            snapshot_at,
            timezone: "UTC".into(),
            display_horizon_days: 180,
            scope_subsidiary_id: None,
            forecast_scenario: "baseline".into(),
        }
    }
}

/// Inputs and publication metadata captured together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    /// Normalized inputs for the planning engine.
    pub snapshot: PlanningSnapshot,
    /// Acceptance counter observed by this transaction.
    pub base_acceptance_seq: i64,
    /// Recoverable discrepancies encountered while loading the snapshot.
    pub warnings: Vec<String>,
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

/// Extracts master data, stock and open work orders in one read-only, repeatable-read transaction.
///
/// Unresolved make routes are left for [mrp_core::validate] to report.
///
/// # Errors
///
/// Returns an error on database failures, invalid calendars or units, an
/// unknown timezone, or a sourcing graph with no finite planning horizon.
pub async fn extract(pool: &PgPool, options: &ExtractOptions) -> Result<Extracted, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let (base_acceptance_seq, common_pool, as_of_date): (i64, Uuid, NaiveDate) = sqlx::query_as(
        "SELECT c.last_acceptance_seq, p.id, ($1::timestamptz AT TIME ZONE $2::text)::date
         FROM mrp_planning_control c CROSS JOIN demand_pool p
         WHERE c.singleton_key AND p.is_default
         ORDER BY c.singleton_key, p.id",
    )
    .bind(options.snapshot_at)
    .bind(&options.timezone)
    .fetch_one(&mut *tx)
    .await
    .map_err(
        |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
            Some("22023") => error::timezone(&options.timezone),
            _ => Error::from(e),
        },
    )?;

    let display_horizon_date = as_of_date
        .checked_add_days(Days::new(options.display_horizon_days.into()))
        .ok_or_else(error::horizon)?;
    let mut snapshot = PlanningSnapshot {
        as_of_date,
        display_horizon_date,
        calc_horizon_date: display_horizon_date,
        common_pool_id: key(common_pool),
        scope_subsidiary_id: options.scope_subsidiary_id.map(key),
        sites: master::sites(&mut tx).await?,
        calendars: master::calendars(&mut tx).await?,
        policies: master::policies(&mut tx).await?,
        sources: Vec::new(),
        boms: Vec::new(),
        opening_stock: Vec::new(),
        blocked_inventory: Vec::new(),
        supplies: Vec::new(),
        demands: Vec::new(),
        hard_allocations: Vec::new(),
    };
    master::load_routes(&mut tx, &options.timezone, &mut snapshot).await?;
    let mut data = Extracted {
        snapshot,
        base_acceptance_seq,
        warnings: Vec::new(),
    };
    stock::load(&mut tx, options.snapshot_at, &mut data).await?;
    work_orders::load(&mut tx, &options.timezone, &mut data.snapshot).await?;
    tx.commit().await?;
    Ok(data)
}
