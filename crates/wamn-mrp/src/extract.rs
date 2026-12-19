//! Read a consistent planning snapshot from the operational catalog.

mod allocations;
mod commitments;
mod horizon;
mod master;
mod orders;
mod stock;
mod transfers;
mod work_orders;

use std::collections::BTreeMap;

use chrono::{DateTime, Days, NaiveDate, Utc};
use mrp_core::{
    Calendar, DemandOccurrence, ExtKey, PlanningSnapshot, PoolNodeKey, SupplyKind,
    SupplyOccurrence, schedule,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{Error, error};

/// Parameters shared by every loader in one extraction.
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    /// Caller-supplied instant defining Day 0 and allocation expiry.
    pub snapshot_at: DateTime<Utc>,
    /// Calendar days from Day 0 to the display horizon.
    pub display_horizon_days: u32,
    /// Owner of the sites in a scoped simulation, or None for all subsidiaries.
    pub scope_subsidiary_id: Option<Uuid>,
    /// Forecast scenario selected for the run.
    pub forecast_scenario: String,
}

impl ExtractOptions {
    /// Starts a consolidated baseline run with a 180-day display horizon.
    pub fn new(snapshot_at: DateTime<Utc>) -> Self {
        Self {
            snapshot_at,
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

pub(crate) fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

pub(crate) fn node(item: Uuid, site: Uuid, pool: Uuid) -> PoolNodeKey {
    PoolNodeKey {
        item_id: key(item),
        site_location_id: key(site),
        demand_pool_id: key(pool),
    }
}

// Collect orders separately while their calendars and policies borrow the snapshot.
struct Occurrences<'a> {
    snapshot: &'a PlanningSnapshot,
    calendars: schedule::CalendarIndex<'a>,
    processing: BTreeMap<(&'a ExtKey, &'a ExtKey), u32>,
    supplies: Vec<SupplyOccurrence>,
    demands: Vec<DemandOccurrence>,
    future_demands: Vec<DemandOccurrence>,
}

impl<'a> Occurrences<'a> {
    fn new(snapshot: &'a PlanningSnapshot) -> Result<Self, Error> {
        Ok(Self {
            snapshot,
            calendars: schedule::CalendarIndex::new(snapshot).map_err(error::receipt_schedule)?,
            processing: snapshot
                .policies
                .iter()
                .map(|p| ((&p.item_id, &p.site_location_id), p.gr_processing_days))
                .collect(),
            supplies: Vec::new(),
            demands: Vec::new(),
            future_demands: Vec::new(),
        })
    }

    fn processing_days(&self, node: &PoolNodeKey) -> u32 {
        self.processing
            .get(&(&node.item_id, &node.site_location_id))
            .copied()
            .unwrap_or(0)
    }

    fn receipt(
        &self,
        kind: SupplyKind,
        id: Uuid,
        durable_key: String,
        node: PoolNodeKey,
        remaining_qty: Decimal,
        fixed_receipt_date: Option<NaiveDate>,
    ) -> Result<SupplyOccurrence, Error> {
        let calendar = self
            .calendars
            .site(&node.site_location_id)
            .map_err(error::receipt_schedule)?;
        let gr_processing_days = self.processing_days(&node);
        let available_date = fixed_receipt_date
            .map(|date| schedule::add_gr_days(&calendar, date, gr_processing_days))
            .transpose()
            .map_err(error::receipt_schedule)?;
        Ok(SupplyOccurrence {
            durable_key,
            kind,
            id: key(id),
            node,
            remaining_qty,
            fixed_receipt_date,
            revised_eta: None,
            available_date,
            start_date: None,
            remaining_run_days: None,
            gr_processing_days,
            commitment_order_type: None,
            src_site_location_id: None,
        })
    }

    fn push_demand(&mut self, demand: DemandOccurrence) {
        if demand.need_date <= self.snapshot.calc_horizon_date {
            self.demands.push(demand);
        } else {
            self.future_demands.push(demand);
        }
    }
}

// Propagation starts on the first working day and adds the run duration
// strictly after that day. Count from the same starting point here.
fn working_days(calendar: &Calendar<'_>, start: NaiveDate, end: NaiveDate) -> Result<u32, Error> {
    let start = calendar
        .next_working_day(start)
        .map_err(error::receipt_schedule)?;
    let days = std::iter::successors(start.succ_opt(), NaiveDate::succ_opt)
        .take_while(|date| *date <= end)
        .filter(|date| calendar.is_working_day(*date))
        .count();
    u32::try_from(days).map_err(|_| error::horizon())
}

fn elapsed_days(start: NaiveDate, end: NaiveDate) -> Option<u32> {
    u32::try_from((end - start).num_days()).ok()
}

/// Extracts master data, stock, orders and commitments in one read-only, repeatable-read transaction.
///
/// The transaction reads the planning timezone together with the acceptance counter.
/// Unresolved make routes are left for [mrp_core::validate] to report.
///
/// # Errors
///
/// Returns an error on database failures, invalid calendars or units, an
/// unknown timezone, unsupported forecast demand, or a sourcing graph with
/// no finite planning horizon.
pub async fn extract(pool: &PgPool, options: &ExtractOptions) -> Result<Extracted, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let (base_acceptance_seq, common_pool, timezone): (i64, Uuid, String) = sqlx::query_as(
        "SELECT c.last_acceptance_seq, p.id, c.planning_timezone
         FROM mrp_planning_control c CROSS JOIN demand_pool p
         WHERE c.singleton_key AND p.is_default
         ORDER BY c.singleton_key, p.id",
    )
    .fetch_one(&mut *tx)
    .await?;
    let as_of_date: NaiveDate =
        sqlx::query_scalar("SELECT ($1::timestamptz AT TIME ZONE $2::text)::date")
            .bind(options.snapshot_at)
            .bind(&timezone)
            .fetch_one(&mut *tx)
            .await
            .map_err(
                |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
                    Some("22023") => error::timezone(&timezone),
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
    master::load_routes(&mut tx, &timezone, &mut snapshot).await?;
    // E8.2 (wrp-46r.2) implements forecast consumption. Until buckets are
    // loaded, reject positive forecasts through the calculation horizon.
    if let Some((item, site)) = sqlx::query_as(
        "SELECT f.item_id, f.site_location_id
         FROM demand_forecast f JOIN location l ON l.id = f.site_location_id
         LEFT JOIN item_planning_policy p
           ON p.item_id = f.item_id AND p.site_location_id = f.site_location_id
         WHERE f.scenario = $1 AND f.quantity > 0
           AND ($2::uuid IS NULL OR l.subsidiary_id = $2)
           AND f.bucket_date <= $3
           AND p.planning_method IS DISTINCT FROM 'none'
         ORDER BY f.item_id, f.site_location_id LIMIT 1",
    )
    .bind(&options.forecast_scenario)
    .bind(options.scope_subsidiary_id)
    .bind(snapshot.calc_horizon_date)
    .fetch_optional(&mut *tx)
    .await?
    {
        return Err(error::unsupported_forecast(item, site));
    }
    let mut data = Extracted {
        snapshot,
        base_acceptance_seq,
        warnings: Vec::new(),
    };
    let inventory = stock::load(&mut tx, options.snapshot_at).await?;
    let mut rows = Occurrences::new(&data.snapshot)?;
    work_orders::load(&mut tx, &timezone, &mut rows).await?;
    let releases = orders::load(&mut tx, &timezone, &mut rows, &mut data.warnings).await?;
    transfers::load(&mut tx, &timezone, &mut rows, &mut data.warnings).await?;
    commitments::load(&mut tx, &mut rows).await?;
    let Occurrences {
        supplies,
        demands,
        future_demands,
        ..
    } = rows;
    data.snapshot.supplies = supplies;
    data.snapshot.demands = demands;
    let reserved = allocations::load(
        &mut tx,
        options.snapshot_at,
        &inventory,
        releases,
        future_demands,
        &mut data,
    )
    .await?;
    stock::aggregate(inventory, &reserved, &mut data.snapshot)?;
    tx.commit().await?;
    Ok(data)
}
