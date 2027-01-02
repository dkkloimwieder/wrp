//! Read a consistent planning snapshot from the operational catalog.

mod allocations;
mod capacity;
pub use capacity::open_weeks;
mod catalog;
pub use catalog::{Catalog, CatalogFault, CatalogFaults, catalog_faults};
mod duration;
mod firm_planned_orders;
mod forecasts;
mod horizon;
mod master;
mod published;
pub use master::cost::{cost_input, cost_snapshot};
pub use published::{PublishedOperation, PublishedWork};
mod orders;
mod stock;
mod transfers;
mod work_orders;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Days, NaiveDate, Utc};
use mrp_core::{
    Calendar, DemandOccurrence, DemandRef, ExtKey, PlanningSnapshot, PoolNodeKey, SupplyOccurrence,
    SupplyType, schedule,
};
use rust_decimal::Decimal;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{Error, error};

/// Grouping of needs for items that can only be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CombineDays {
    /// Use the planning policy of each item.
    Item,
    /// Combine needs within this many calendar days. Zero keeps them separate.
    ///
    /// Applies to MRP items with the rule L4L or POQ and only make sources.
    Days(u32),
}

/// Parameters shared by every loader in one extraction.
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    /// Override the system capacity setting for this extraction.
    pub plan_capacity: Option<bool>,
    /// Override the system setting that combines the needs of made items.
    pub combine_days: Option<CombineDays>,
    /// Caller-supplied instant defining Day 0 and allocation expiry.
    pub snapshot_at: DateTime<Utc>,
    /// Calendar days from Day 0 to the display horizon.
    pub display_horizon_days: u32,
    /// Owner of the sites in a scoped simulation, or None for all subsidiaries.
    pub scope_subsidiary_id: Option<Uuid>,
    /// Forecast scenario selected for the run.
    pub forecast_scenario: String,
    /// Replaces the system load limit, from 1 to 100 percent.
    ///
    /// A limit stored on a work center still wins. A run reports this value as
    /// its system percentage.
    pub capacity_limit_pct: Option<Decimal>,
    /// Replaces the preferred buffer of the system in site working days.
    pub capacity_buffer_days: Option<u32>,
    /// Last day to read for later planning days. Leave it empty for a normal run.
    ///
    /// The calculation horizon of the snapshot is then at least this day. The
    /// snapshot holds the sources, BOM revisions, capacity exceptions and demand
    /// for each planning day whose own horizon is not later.
    /// [mrp_core::horizon::calculation_horizon] and [mrp_core::window::demands]
    /// give the horizon and the demand of such a day.
    /// A make source needs one BOM revision for the whole range. Otherwise its
    /// revision is empty.
    pub read_through: Option<NaiveDate>,
    /// Orders and stock that a simulation uses in place of the stored rows.
    pub rows: Rows,
}

/// Which orders and which stock an extraction uses. The default is the stored rows.
///
/// The catalog always comes from the database. Production runs use only the default.
#[derive(Debug, Clone, Default)]
pub struct Rows {
    /// Sales in place of all stored orders.
    ///
    /// The snapshot then has no forecast, no purchase, no transfer, no work order, no firm
    /// planned order, no reservation and no hours of existing work.
    pub sales: Option<Arc<[GivenSale]>>,
    /// Whether the snapshot has no opening stock.
    pub without_stock: bool,
    /// Whether all reservations are left out. The reserved units are then free.
    pub without_reservations: bool,
}

/// An open sales line that is in no table. It belongs to the default demand pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GivenSale {
    /// Key of the line.
    pub line_id: Uuid,
    /// Business number of the order.
    pub order: String,
    /// Number of the line in its order.
    pub line_number: u32,
    /// Sold item.
    pub item_id: Uuid,
    /// Site that sells the item.
    pub site_location_id: Uuid,
    /// Need date in the planning time zone.
    pub need_date: NaiveDate,
    /// Open quantity in base units.
    pub quantity: Decimal,
}

impl ExtractOptions {
    /// Starts a consolidated baseline run with a 180-day display horizon.
    pub fn new(snapshot_at: DateTime<Utc>) -> Self {
        Self {
            plan_capacity: None,
            combine_days: None,
            snapshot_at,
            display_horizon_days: 180,
            scope_subsidiary_id: None,
            forecast_scenario: "baseline".into(),
            capacity_limit_pct: None,
            capacity_buffer_days: None,
            read_through: None,
            rows: Rows::default(),
        }
    }
}

/// Inputs and publication metadata captured together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    /// Normalized inputs for the planning engine.
    pub snapshot: PlanningSnapshot,
    /// Open firm sales for capable to promise. MRP gives them no priority.
    pub firm_sales: BTreeSet<DemandRef>,
    /// Firming counter observed by this transaction.
    pub base_firming_seq: i64,
    /// Days of needs combined for made items, or None for the policy of each item.
    pub combine_days: Option<u32>,
    /// Recoverable discrepancies encountered while loading the snapshot.
    pub warnings: Vec<String>,
}

/// Settings used by one extraction, known even if a later read fails.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UsedSettings {
    pub(crate) plan_capacity: bool,
    pub(crate) combine_days: Option<u32>,
    pub(crate) sales_date: &'static str,
    pub(crate) tolerance: Option<i32>,
    pub(crate) period: i32,
    pub(crate) start: &'static str,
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
    schedule: published::Schedule,
    all_inputs: bool,
    snapshot: &'a PlanningSnapshot,
    calendars: schedule::CalendarIndex<'a>,
    processing: BTreeMap<(&'a ExtKey, &'a ExtKey), u32>,
    supplies: Vec<SupplyOccurrence>,
    demands: Vec<DemandOccurrence>,
    future_demands: Vec<DemandOccurrence>,
    firm_sales: BTreeSet<DemandRef>,
}

impl<'a> Occurrences<'a> {
    fn new(
        snapshot: &'a PlanningSnapshot,
        schedule: published::Schedule,
        all_inputs: bool,
    ) -> Result<Self, Error> {
        Ok(Self {
            snapshot,
            schedule,
            all_inputs,
            calendars: schedule::CalendarIndex::new(snapshot).map_err(error::receipt_schedule)?,
            processing: snapshot
                .policies
                .iter()
                .map(|p| ((&p.item_id, &p.site_location_id), p.gr_processing_days))
                .collect(),
            supplies: Vec::new(),
            demands: Vec::new(),
            future_demands: Vec::new(),
            firm_sales: BTreeSet::new(),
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
        supply_type: SupplyType,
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
            mrp_dates: None,
            durable_key,
            supply_type,
            id: key(id),
            node,
            remaining_qty,
            received_qty: Decimal::ZERO,
            withheld_qty: Decimal::ZERO,
            start_qty: None,
            started: false,
            fixed_receipt_date,
            wanted_date: None,
            revised_eta_date: None,
            available_date,
            start_date: None,
            remaining_run_days: None,
            gr_processing_days,
            firm_planned_order_type: None,
            src_site_location_id: None,
            item_source_id: None,
            vendor_id: None,
            bom_id: None,
            vendor_calendar_id: None,
        })
    }

    fn push_demand(&mut self, demand: DemandOccurrence) {
        if demand.need_date <= self.snapshot.calc_horizon_date
            || (self.all_inputs && demand.enables_supply.is_some())
        {
            self.demands.push(demand);
        } else {
            self.future_demands.push(demand);
        }
    }
}

fn working_days(calendar: &Calendar<'_>, start: NaiveDate, end: NaiveDate) -> Result<u32, Error> {
    schedule::working_days(calendar, start, end).map_err(error::receipt_schedule)
}

// The first date of an order counts only if the order is now expected later.
fn before(first: Option<NaiveDate>, expected: Option<NaiveDate>) -> Option<NaiveDate> {
    first.filter(|date| expected.is_some_and(|day| *date < day))
}

fn elapsed_days(start: NaiveDate, end: NaiveDate) -> Option<u32> {
    u32::try_from((end - start).num_days()).ok()
}

/// Reads the planning inputs in one read-only, repeatable-read transaction.
///
/// The transaction reads the planning timezone together with the firming counter.
/// Unresolved make routes are left for [mrp_core::validate] to report.
///
/// # Errors
///
/// Returns an error on database failures, invalid calendars or units, an
/// unknown timezone, or a sourcing graph with no finite planning horizon.
pub async fn extract(pool: &PgPool, options: &ExtractOptions) -> Result<Extracted, Error> {
    Ok(extract_snapshot(pool, options, &mut None).await?.0)
}

/// Reads the planning inputs on an open connection.
///
/// Several calls in one transaction see the same data if it is a repeatable
/// read transaction. The caller begins it with [begin_read] and ends it. This function
/// does not write.
///
/// # Errors
///
/// Returns the same errors as [extract].
pub async fn extract_on(
    db: &mut PgConnection,
    options: &ExtractOptions,
) -> Result<Extracted, Error> {
    Ok(read_inputs(db, options, &mut None, None, None).await?.0)
}

/// Opens a read-only, repeatable-read transaction for the inputs of a plan.
///
/// A deletion of the data empties whole tables, and a transaction with an older state then
/// sees them as empty. So each read of start data holds a shared lock on `mrp_run` from
/// its begin, and the deletion takes the exclusive lock first. The two wait for each other.
/// Reads never wait for other reads or for a run. LOCK takes no snapshot, so a read that
/// had to wait sees the complete new state.
///
/// # Errors
///
/// Returns an error for a database failure.
pub async fn begin_read(pool: &PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    sqlx::query("LOCK TABLE mrp_run IN ACCESS SHARE MODE")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

pub(crate) async fn extract_snapshot(
    pool: &PgPool,
    options: &ExtractOptions,
    used: &mut Option<UsedSettings>,
) -> Result<(Extracted, Option<String>), Error> {
    let mut tx = begin_read(pool).await?;
    let result = read_inputs(&mut tx, options, used, None, None).await?;
    tx.commit().await?;
    Ok(result)
}

/// Hours behind the MRP dates of a simulation start.
#[derive(Debug, Default)]
pub struct OpeningHours {
    /// Slots in the last published schedule.
    pub published: PublishedWork,
    /// Valid fallback days by job and BOM operation.
    pub stored: BTreeMap<ExtKey, BTreeMap<ExtKey, mrp_core::StoredOperation>>,
}

struct WorkHours<'a> {
    progress: &'a crate::progress::Progress,
    schedule: &'a published::Schedule,
    stored: Option<&'a mut BTreeMap<ExtKey, BTreeMap<ExtKey, mrp_core::StoredOperation>>>,
}

/// Reads a simulation start with the bookings behind the MRP dates.
///
/// # Errors
///
/// Returns the same errors as [extract_on].
pub async fn extract_with_work(
    db: &mut PgConnection,
    options: &ExtractOptions,
    sales_date: &str,
) -> Result<(Extracted, OpeningHours), Error> {
    let mut work = OpeningHours::default();
    let (data, _) = read_inputs(
        db,
        options,
        &mut None,
        None,
        Some(Consumer::Simulation {
            work: &mut work,
            sales_date,
        }),
    )
    .await?;
    Ok((data, work))
}

/// Reads live material for a schedule without estimating new production.
///
/// # Errors
/// Returns catalog, order, inventory and database errors from extraction.
pub async fn schedule_material(
    db: &mut PgConnection,
    options: &ExtractOptions,
    sales_date: &str,
    scheduled: &BTreeSet<Uuid>,
    ejected: &BTreeSet<Uuid>,
) -> Result<PlanningSnapshot, Error> {
    let mut options = options.clone();
    options.plan_capacity = Some(false);
    Ok(read_inputs(
        db,
        &options,
        &mut None,
        None,
        Some(Consumer::Schedule {
            scheduled,
            ejected,
            sales_date,
        }),
    )
    .await?
    .0
    .snapshot)
}

// Only these readers have a sales date choice from an earlier snapshot.
enum Consumer<'a> {
    Simulation {
        work: &'a mut OpeningHours,
        sales_date: &'a str,
    },
    Schedule {
        scheduled: &'a BTreeSet<Uuid>,
        ejected: &'a BTreeSet<Uuid>,
        sales_date: &'a str,
    },
}

async fn read_inputs(
    db: &mut PgConnection,
    options: &ExtractOptions,
    used: &mut Option<UsedSettings>,
    mut editing: Option<&mut catalog::Faults>,
    consumer: Option<Consumer<'_>>,
) -> Result<(Extracted, Option<String>), Error> {
    let (mut work, scheduled, saved_sales_date) = match consumer {
        None => (None, None, None),
        Some(Consumer::Simulation { work, sales_date }) => (Some(work), None, Some(sales_date)),
        Some(Consumer::Schedule {
            scheduled,
            ejected,
            sales_date,
        }) => (None, Some((scheduled, ejected)), Some(sales_date)),
    };
    if let Some(limit) = options.capacity_limit_pct
        && !(Decimal::ONE..=Decimal::ONE_HUNDRED).contains(&limit)
    {
        return Err(error::invalid_option("capacity_limit_pct", limit));
    }
    // The capacity percentage is non-null. A null result here means this run opted out.
    let (
        base_firming_seq,
        common_pool,
        timezone,
        capacity_limit_pct,
        buffer_days,
        max_plan_rows,
        combine_days,
        tolerance,
        period,
        start,
        sales_date,
    ) = sqlx::query_as::<_, (i64, Uuid, String, Option<String>, i32, Option<i64>, Option<i32>, Option<i32>, i32, String, String)>(
        "SELECT c.last_firming_seq, p.id, s.timezone,
                CASE WHEN coalesce($1, s.plan_capacity) THEN trim_scale(s.capacity_limit_pct)::text END,
                s.capacity_buffer_days, s.max_plan_rows, s.combine_days,
                s.open_order_tolerance_days, s.capacity_period_days, s.combine_start, s.sales_date
         FROM mrp_planning_control c JOIN system_setting s USING (singleton_key)
         CROSS JOIN demand_pool p
         WHERE c.singleton_key AND p.is_default
         ORDER BY c.singleton_key, p.id",
    )
    .bind(options.plan_capacity)
    .fetch_one(&mut *db)
    .await?;
    let capacity_limit_pct = capacity_limit_pct.map(|system| match options.capacity_limit_pct {
        Some(limit) => limit.normalize().to_string(),
        None => system,
    });
    let plan_capacity = capacity_limit_pct.is_some();
    let combine_days = match options.combine_days {
        Some(CombineDays::Item) => None,
        Some(CombineDays::Days(days)) => Some(days),
        None => combine_days
            .map(|days| master::days("combine_days", days))
            .transpose()?,
    };
    let (start, combine_start) = match start.as_str() {
        "fixed" => ("fixed", mrp_core::CombineStart::Fixed),
        "first_need" => ("first_need", mrp_core::CombineStart::FirstNeed),
        _ => return Err(error::unknown("combine_start", start)),
    };
    let sales_date = match saved_sales_date.unwrap_or(&sales_date) {
        "promised" => "promised",
        "requested" => "requested",
        other => return Err(error::unknown("sales_date", other.to_owned())),
    };
    *used = Some(UsedSettings {
        sales_date,
        tolerance,
        period,
        start,
        plan_capacity,
        combine_days,
    });
    let snapshot_date: NaiveDate = sqlx::query_scalar(concat!(
        "SELECT ",
        crate::planning_date_sql!("$1", "$2::text")
    ))
    .bind(options.snapshot_at)
    .bind(&timezone)
    .fetch_one(&mut *db)
    .await
    .map_err(
        |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
            Some("22023") => error::timezone(&timezone),
            _ => Error::from(e),
        },
    )?;

    let display_horizon_date = snapshot_date
        .checked_add_days(Days::new(options.display_horizon_days.into()))
        .ok_or_else(error::horizon)?;
    let mut snapshot = PlanningSnapshot {
        combine_start,
        round_up_small_needs: false,
        open_order_tolerance_days: tolerance
            .map(|n| master::days("open_order_tolerance_days", n))
            .transpose()?,
        max_plan_rows,
        capacity: None,
        snapshot_date,
        display_horizon_date,
        // The routes extend this date, but never shorten it.
        calc_horizon_date: options
            .read_through
            .map_or(display_horizon_date, |date| date.max(display_horizon_date)),
        common_pool_id: key(common_pool),
        scope_subsidiary_id: options.scope_subsidiary_id.map(key),
        sites: master::sites(db, editing.as_deref_mut()).await?,
        calendars: master::calendars(db, editing.as_ref().is_some_and(|f| f.stand_in)).await?,
        policies: master::policies(db).await?,
        sources: Vec::new(),
        boms: Vec::new(),
        opening_stock: Vec::new(),
        blocked_inventory: Vec::new(),
        supplies: Vec::new(),
        demands: Vec::new(),
        hard_allocations: Vec::new(),
        retained_orders: Default::default(),
    };
    let catalog_only = editing.is_some();
    let revisions =
        master::load_routes(db, &timezone, &mut snapshot, combine_days, editing).await?;
    let mut warnings = Vec::new();
    if catalog_only {
        return Ok((
            Extracted {
                firm_sales: BTreeSet::new(),
                snapshot,
                base_firming_seq,
                combine_days,
                warnings,
            },
            capacity_limit_pct,
        ));
    }
    let operations = master::operations(db, revisions).await?;
    let mut replenishing = BTreeSet::new();
    let mut missing_orders = 0;
    let progress = if options.rows.sales.is_some() {
        crate::progress::Progress::default()
    } else {
        crate::progress::Progress::read(db).await?
    };
    let schedule = published::load(
        db,
        options,
        &timezone,
        snapshot_date,
        &progress,
        work.as_deref_mut().map(|w| &mut w.published),
    )
    .await?;
    if plan_capacity {
        replenishing = capacity::replenishing_revisions(&snapshot);
        let centers = operations
            .iter()
            .filter_map(|op| op.route_center(&replenishing))
            .collect();
        let (mut input, missing) = capacity::load(
            db,
            options,
            &timezone,
            snapshot.calc_horizon_date,
            centers,
            &mut warnings,
            WorkHours {
                progress: &progress,
                schedule: &schedule,
                stored: work.map(|w| &mut w.stored),
            },
        )
        .await?;
        input.period_days = master::days("capacity_period_days", period)?;
        input.capacity_buffer_days = match options.capacity_buffer_days {
            Some(days) => days,
            None => u32::try_from(buffer_days)
                .map_err(|_| error::unknown("capacity_buffer_days", buffer_days))?,
        };
        snapshot.capacity = Some(input);
        missing_orders = missing;
    }
    if scheduled.is_none() {
        master::load_durations(db, operations, &replenishing, &mut snapshot).await?;
    }
    if let Some(input) = &snapshot.capacity {
        capacity::check(&replenishing, input, missing_orders, &mut warnings)?;
    }
    let mut data = Extracted {
        firm_sales: BTreeSet::new(),
        snapshot,
        base_firming_seq,
        combine_days,
        warnings,
    };
    let inventory = if options.rows.without_stock {
        Vec::new()
    } else {
        stock::load(db, options.snapshot_at, &timezone, snapshot_date).await?
    };
    let mut rows = Occurrences::new(&data.snapshot, schedule, scheduled.is_some())?;
    let (mut pending_inputs, mut releases) = (Vec::new(), orders::Releases::default());
    if let Some(sales) = &options.rows.sales {
        for sale in sales.iter() {
            rows.push_demand(orders::given_sale(sale, common_pool));
        }
    } else {
        pending_inputs = work_orders::load(db, &timezone, &mut rows, scheduled, &progress).await?;
        releases = orders::load(
            db,
            &timezone,
            sales_date,
            options,
            &mut rows,
            &mut data.warnings,
        )
        .await?;
        transfers::load(db, &timezone, &mut rows, &mut data.warnings).await?;
        firm_planned_orders::load(db, &mut rows).await?;
    }
    let Occurrences {
        supplies,
        demands,
        future_demands,
        ..
    } = rows;
    let mut firm_sales = rows.firm_sales;
    data.snapshot.supplies = supplies;
    data.snapshot.demands = demands;
    // Collect independently of reservation retention and forecast matching.
    let estimates = horizon::coverage(&data.snapshot, &mut data.warnings);
    let estimated_nodes: BTreeSet<_> = data
        .snapshot
        .sources
        .iter()
        .filter(|s| estimates.contains_key(&s.id))
        .map(|s| (&s.item_id, &s.site_location_id))
        .collect();
    let mut candidates: Vec<_> = future_demands
        .iter()
        .filter(|d| {
            d.quantity > Decimal::ZERO
                && estimated_nodes.contains(&(&d.node.item_id, &d.node.site_location_id))
        })
        .cloned()
        .collect();
    if !estimated_nodes.is_empty() {
        for input in &pending_inputs {
            let node = input.node();
            if input.has_open_quantity()
                && estimated_nodes.contains(&(&node.item_id, &node.site_location_id))
            {
                candidates.push(input.clone().into_demand()?);
            }
        }
    }
    // A reservation connects stored units with stored needs. Without them, the units are free.
    let reserved = if options.rows.sales.is_some() || options.rows.without_reservations {
        BTreeMap::new()
    } else {
        allocations::load(
            db,
            options.snapshot_at,
            &inventory,
            releases,
            &future_demands,
            pending_inputs,
            &mut data,
        )
        .await?
    };
    stock::aggregate(inventory, &reserved, &mut data.snapshot)?;
    forecasts::load(
        db,
        options,
        common_pool,
        future_demands,
        &mut data.snapshot,
        &estimates,
        &mut candidates,
    )
    .await?;
    // CTP can only protect sales retained by the forecast window.
    if !firm_sales.is_empty() {
        data.firm_sales = data
            .snapshot
            .demands
            .iter()
            .filter_map(|row| firm_sales.take(&row.demand))
            .collect();
    }
    horizon::warnings(&data.snapshot, &estimates, &candidates, &mut data.warnings)?;
    Ok((data, capacity_limit_pct))
}
