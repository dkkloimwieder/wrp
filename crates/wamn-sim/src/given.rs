//! Orders of a run that are in no table of the database.
//!
//! All policies, conditions and trials get the same orders. The start of a run draws them
//! before it stores the run, so a wrong setting never gives a failed run.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use mrp_core::{DemandRef, ExtKey, NodeKey, OpeningStock, PlanningSnapshot, PoolNodeKey};
use rust_decimal::Decimal;
use sim_core::charts::SalesLineOwner;
use sim_core::settings::{GeneratedOrders, GeneratedStock, RunSettings, SettingFault, StockFrom};
use sqlx::PgConnection;
use uuid::Uuid;
use wamn_mrp::{GivenSale, Rows};

use crate::generate::catalog::{self, Catalog};
use crate::generate::factory::Factory;
use crate::generate::load::{CenterLoad, LoadLine, of_lines};
use crate::generate::orders::{self, SalesDates, SalesLine};
use crate::generate::profile::{DemandProfile, GivenSale as ProfileSale};
use crate::generate::stock::Stock;
use crate::generate::{
    DemandFault, LoadSettings, MAX_LINES, OrderSettings, Peak, Quantity, StockSettings,
};
use crate::{Error, Progress, error, warm_up};

/// Separates the values of a key. No business number has it.
const SEPARATOR: &str = "\u{1f}";

/// The generated orders of a run.
pub(crate) struct GivenOrders {
    /// The open sales lines for MRP.
    pub(crate) sales: Arc<[GivenSale]>,
    /// The key of each of these lines.
    pub(crate) lines: Vec<ExtKey>,
    /// Order, customer and numbers of each line.
    pub(crate) owners: BTreeMap<ExtKey, SalesLineOwner>,
    /// All items with a sale at their site.
    pub(crate) sold: BTreeSet<NodeKey>,
    /// The average demand.
    pub(crate) profile: Arc<DemandProfile>,
    /// Parts, operations and work centers. Absent for quantities without a load.
    pub(crate) factory: Option<Arc<Factory>>,
    /// First day and number of days of the main part.
    pub(crate) main: (NaiveDate, u32),
    /// Facts about the orders that do not prevent the run.
    pub(crate) warnings: Vec<String>,
}

fn order_settings(settings: &GeneratedOrders) -> OrderSettings {
    OrderSettings {
        orders: settings.orders,
        lines_per_order: settings.lines_per_order,
        items: settings.items,
        min_levels: settings.min_levels,
        sales_days: settings.sales_days,
        quantity: match settings.load_percent {
            Some(load_percent) => Quantity::Load(LoadSettings {
                load_percent,
                peak: settings.has_peak().then(|| Peak {
                    percent: settings.peak_percent.unwrap_or(100),
                    day: settings.peak_day.unwrap_or(0),
                    length_days: settings.peak_length_days.unwrap_or(1),
                }),
                variation_percent: settings.quantity_variation_percent.unwrap_or(0),
                top_items_percent: settings.top_items_percent.unwrap_or(20),
            }),
            None => Quantity::Range {
                min: settings.min_qty.unwrap_or(1),
                max: settings.max_qty.unwrap_or(1),
            },
        },
        seed: settings.seed,
    }
}

pub(crate) fn stock_settings(settings: &GeneratedStock) -> StockSettings {
    StockSettings {
        cover_lead_time: settings.cover_lead_time,
        min_cover_days: settings.min_cover_days,
        max_cover_days: settings.max_cover_days,
        min_stock_percent: settings.min_stock_percent,
        max_stock_percent: settings.max_stock_percent,
        empty_items_percent: settings.empty_items_percent,
        seed: settings.seed,
    }
}

/// Returns which rows an extraction of this run uses.
pub(crate) fn rows(run: &RunSettings, sales: Option<Arc<[GivenSale]>>) -> Rows {
    Rows {
        sales,
        without_stock: matches!(
            run.effective_stock_from(),
            StockFrom::Generated | StockFrom::None
        ),
        // The simulation gives its units to the needs by date.
        without_reservations: true,
    }
}

/// Returns a fault of the generated orders with the name of its setting.
fn orders_fault(fault: DemandFault, settings: &GeneratedOrders) -> Error {
    let load = settings.load_percent.unwrap_or_default();
    let (name, message) = match fault {
        DemandFault::NoItem | DemandFault::TooFewItems { .. } => (
            "items",
            "finds no item for a sale. An item needs a planning policy, an active make or \
             transfer source with a complete BOM, and a sales unit that is not a part of a whole \
             item."
                .to_owned(),
        ),
        DemandFault::TooFewLevels { deepest } => (
            "min_levels",
            format!("leaves no item. The deepest BOM at the chosen sites has {deepest} levels."),
        ),
        DemandFault::NoCustomer => ("", "needs at least one active customer".to_owned()),
        DemandFault::NoWorkingDay { item, site } => (
            "sales_days",
            format!("gives no working day for the item {item} at site {site}"),
        ),
        DemandFault::LateDate { field } => (field, "takes the date past year 9999".to_owned()),
        DemandFault::TooManyLines { lines, sites } => {
            let sites = match sites {
                1 => "1 site".to_owned(),
                sites => format!("{sites} sites"),
            };
            (
                "orders",
                format!(
                    "gives {lines} sales lines at {sites}, with the earlier and later orders. \
                     The limit is {MAX_LINES}."
                ),
            )
        }
        DemandFault::PeakTooHigh { most } => (
            "peak_percent",
            format!(
                "must be at most {most} with peak_length_days {} and sales_days {}. Use a \
                 shorter peak or more days.",
                settings.peak_length_days.unwrap_or_default(),
                settings.sales_days
            ),
        ),
        DemandFault::LoadTooLow {
            work_center,
            site,
            percent,
        } => (
            "load_percent",
            format!(
                "cannot be {load}. With 1 unit for each line, the work center {work_center} at \
                 {site} already has {percent} percent. Use fewer orders or items."
            ),
        ),
        DemandFault::LoadTooHigh { item, percent } => (
            "load_percent",
            format!(
                "cannot be {load}. The quantity of the item {item} reaches its limit at \
                 {percent} percent."
            ),
        ),
        DemandFault::NoOpenHours => (
            "load_percent",
            "finds no work center with open hours for the chosen items".to_owned(),
        ),
        DemandFault::LargeQuantity { item } => (
            quantity_field(settings),
            format!("gives a quantity above the limit for the item {item}"),
        ),
        DemandFault::NoLeadTime { .. } | DemandFault::OutOfRange => (
            quantity_field(settings),
            "gives quantities above the numbers of MRP".to_owned(),
        ),
    };
    let field = match name {
        "" => "generated_orders".to_owned(),
        name => format!("generated_orders.{name}"),
    };
    error::invalid_settings(vec![SettingFault::new(field, message)])
}

fn quantity_field(settings: &GeneratedOrders) -> &'static str {
    match settings.load_percent {
        Some(_) => "load_percent",
        None => "max_qty",
    }
}

/// Returns a fault of the generated stock.
pub(crate) fn stock_fault(fault: DemandFault) -> Error {
    let message = match fault {
        DemandFault::NoLeadTime { item } => format!(
            "finds no date for an order of the item {item}. Check the calendars of its source."
        ),
        DemandFault::LargeQuantity { item } => {
            format!("gives a quantity above the limit for the item {item}")
        }
        _ => "gives quantities above the numbers of MRP".to_owned(),
    };
    error::invalid_settings(vec![SettingFault::new("generated_stock", message)])
}

/// Names the needed items that get no generated stock by a rule.
pub(crate) fn without_stock(stock: &Stock) -> Vec<String> {
    let mut warnings = Vec::new();
    match stock.not_planned {
        0 => {}
        1 => warnings.push(
            "The sales need 1 item that MRP does not plan. It starts without stock.".to_owned(),
        ),
        count => warnings.push(format!(
            "The sales need {count} items that MRP does not plan. They start without stock."
        )),
    }
    match stock.other_pool {
        0 => {}
        1 => warnings.push(
            "Another demand pool than the default one needs 1 item. The generated stock has \
             nothing for this need."
                .to_owned(),
        ),
        count => warnings.push(format!(
            "Other demand pools than the default one need {count} items. The generated stock has \
             nothing for this need."
        )),
    }
    warnings
}

/// Returns the generated stock in the form of MRP, in the default demand pool.
pub(crate) fn opening_stock(stock: Stock, pool: &ExtKey) -> Vec<OpeningStock> {
    let rows = stock.rows.into_iter().map(|row| OpeningStock {
        node: PoolNodeKey {
            item_id: row.node.item_id,
            site_location_id: row.node.site_location_id,
            demand_pool_id: pool.clone(),
        },
        free_qty: row.units,
        expiring: BTreeMap::new(),
        hard_inventory: BTreeMap::new(),
    });
    rows.collect()
}

fn unknown_site() -> SettingFault {
    SettingFault::new("generated_orders.site", "is not the number of a site")
}

/// Returns a fault if no site has the number in the settings.
///
/// # Errors
///
/// Returns database failures.
pub(crate) async fn site_fault(
    db: &mut PgConnection,
    run: &RunSettings,
) -> Result<Option<SettingFault>, Error> {
    let site = run.generated_orders.as_ref();
    let Some(site) = site.and_then(|settings| settings.site.as_deref()) else {
        return Ok(None);
    };
    let sites = catalog::sites(db, Some(site), None).await?;
    Ok(sites.is_empty().then(unknown_site))
}

/// Returns the items with a generated sale, or nothing for a run with live orders.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) if no item qualifies, and database
/// failures.
pub(crate) async fn sold(
    db: &mut PgConnection,
    run: &RunSettings,
) -> Result<Option<BTreeSet<NodeKey>>, Error> {
    let Some(settings) = &run.generated_orders else {
        return Ok(None);
    };
    let days = (run.start_date, 1);
    let catalog = catalog::read(db, settings.site.as_deref(), run.start_date, days).await?;
    if settings.site.is_some() && catalog.sites.is_empty() {
        return Err(error::invalid_settings(vec![unknown_site()]));
    }
    let sold = orders::sold_items(&catalog, &order_settings(settings));
    sold.map(Some)
        .map_err(|fault| orders_fault(fault, settings))
}

/// Draws the orders of a run, or returns nothing for a run with live orders.
///
/// The settings must have every value, also the first day with a sale.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) if the catalog cannot give these
/// orders, [unsupported data](Error::is_unsupported_data) if a load needs costs that are not
/// complete, and database failures.
///
/// `behind` is the default warm-up if the caller already knows it.
pub(crate) async fn orders(
    db: &mut PgConnection,
    run: &RunSettings,
    timezone: &str,
    behind: Option<u32>,
) -> Result<Option<GivenOrders>, Error> {
    let Some(settings) = run.generated_orders.clone() else {
        return Ok(None);
    };
    let fault = |fault| orders_fault(fault, &settings);
    let outside = || error::out_of_range("the last date of the orders");
    let horizon = run
        .policies
        .iter()
        .map(|policy| policy.display_horizon_days);
    let horizon = horizon.max().unwrap_or(0);
    // A plan of the last extra day sees its horizon and the needs behind it, up to the lead
    // times of the chain. A shorter warm-up of the run has no part in this.
    let behind = match behind {
        Some(days) => days,
        None => warm_up::default_days(db, run).await?,
    };
    let last = run.last_date().and_then(|date| date.pred_opt());
    let last = last
        .and_then(|date| date.checked_add_days(Days::new(u64::from(horizon) + u64::from(behind))));
    let dates = SalesDates::new(
        run.start_date,
        settings.min_days.unwrap_or(0),
        run.counted_from().ok_or_else(outside)?,
        settings.sales_days,
        last.unwrap_or(NaiveDate::MAX),
    );
    let dates = dates.map_err(fault)?;
    let site = settings.site.as_deref();
    let catalog = catalog::read(db, site, run.start_date, dates.range()).await?;
    if site.is_some() && catalog.sites.is_empty() {
        return Err(error::invalid_settings(vec![unknown_site()]));
    }
    let factory = match settings.load_percent {
        Some(_) => Some(Arc::new(read_factory(db, run, timezone).await?)),
        None => None,
    };
    let days = run.simulated_days();
    let selling_days = days
        .saturating_sub(settings.min_days.unwrap_or(0).into())
        .max(1);
    let selling_days = u32::try_from(selling_days).unwrap_or(u32::MAX);
    let numbers = order_settings(&settings);
    let draw = move |_: &Progress| {
        let profile = DemandProfile::from_settings(
            &catalog,
            factory.as_deref(),
            &numbers,
            &dates,
            selling_days,
        )?;
        let lines = orders::generate(&catalog, &profile, &numbers, &dates)?;
        Ok((catalog, factory, dates, profile, lines))
    };
    let drawn = Arc::<Progress>::default().blocking(draw).await?;
    let (catalog, factory, dates, profile, lines) = drawn.map_err(fault)?;
    let sold = orders::sold_items(&catalog, &order_settings(&settings)).map_err(fault)?;
    let (sales, owners) = keyed(db, &catalog, &lines).await?;
    let main = (dates.main(), settings.sales_days);
    let mut warnings = Vec::new();
    warnings.extend(small_sites(&settings, &catalog, &sold, run));
    if let Some(factory) = &factory {
        let loads = sales_load(factory, &sales, main).map_err(fault)?;
        warnings.extend(above_capacity(run, &loads));
    }
    let counted = run.counted_from().zip(run.end_date());
    let is_due =
        |sale: &GivenSale| counted.is_some_and(|(from, end)| (from..end).contains(&sale.need_date));
    if !sales.iter().any(is_due) {
        warnings.push("No order is due in the counted days.".to_owned());
    }
    Ok(Some(GivenOrders {
        lines: sales
            .iter()
            .map(|sale| ExtKey(sale.line_id.to_string()))
            .collect(),
        sales: sales.into(),
        owners,
        sold,
        profile: Arc::new(profile),
        factory,
        main,
        warnings,
    }))
}

/// Reads the parts and the operations for the days of the run.
///
/// The range depends on no policy, so all choices of the policies have the same stock.
pub(crate) async fn read_factory(
    db: &mut PgConnection,
    run: &RunSettings,
    timezone: &str,
) -> Result<Factory, Error> {
    let end = run.end_date().unwrap_or(run.start_date);
    catalog::factory(db, timezone, run.start_date, end).await
}

/// Gives each line a key from its content, so equal lines of two runs have equal keys.
async fn keyed(
    db: &mut PgConnection,
    catalog: &Catalog,
    lines: &[SalesLine],
) -> Result<(Vec<GivenSale>, BTreeMap<ExtKey, SalesLineOwner>), Error> {
    let number = |line: &SalesLine| format!("{}-{}", line.order, line.line);
    let texts = lines.iter().flat_map(|line| {
        let customer = &catalog.customers[line.customer].number;
        let item = &catalog.sites[line.site].items[line.item].number;
        let quantity = line.base_quantity.normalize().to_string();
        let date = line.date.to_string();
        [
            ["order", &line.order, customer].join(SEPARATOR),
            ["line", &number(line), item, &date, &quantity].join(SEPARATOR),
        ]
    });
    let texts: Vec<_> = texts.collect();
    let keys = catalog::keys(db, &texts).await?;
    let (mut sales, mut owners) = (Vec::with_capacity(lines.len()), BTreeMap::new());
    for (line, keys) in lines.iter().zip(keys.chunks_exact(2)) {
        let site = &catalog.sites[line.site];
        let (order_id, line_id) = (keys[0], keys[1]);
        sales.push(GivenSale {
            line_id,
            order: line.order.clone(),
            line_number: line.line,
            item_id: uuid(&site.items[line.item].id),
            site_location_id: uuid(&site.id),
            need_date: line.date,
            quantity: line.base_quantity,
        });
        let owner = SalesLineOwner {
            sales_order_id: ExtKey(order_id.to_string()),
            customer_id: catalog.customers[line.customer].id.clone(),
            numbers: Some((line.order.clone(), number(line))),
        };
        owners.insert(ExtKey(line_id.to_string()), owner);
    }
    Ok((sales, owners))
}

fn uuid(key: &ExtKey) -> Uuid {
    let Ok(id) = Uuid::try_parse(&key.0) else {
        unreachable!("the key {} of the catalog must be a UUID", key.0);
    };
    id
}

pub(crate) fn node_of(sale: &GivenSale) -> NodeKey {
    NodeKey {
        item_id: ExtKey(sale.item_id.to_string()),
        site_location_id: ExtKey(sale.site_location_id.to_string()),
    }
}

fn sales_load(
    factory: &Factory,
    sales: &[GivenSale],
    days: (NaiveDate, u32),
) -> Result<Vec<CenterLoad>, DemandFault> {
    let sales = sales.iter();
    let sales = sales.map(|sale| (node_of(sale), sale.need_date, sale.quantity));
    load_of(factory, sales, days)
}

/// Returns the load of the sales that are due in some days.
pub(crate) fn load_of(
    factory: &Factory,
    sales: impl Iterator<Item = (NodeKey, NaiveDate, Decimal)>,
    (first, days): (NaiveDate, u32),
) -> Result<Vec<CenterLoad>, DemandFault> {
    let lines = sales.filter_map(|(node, date, quantity)| {
        let day = u32::try_from((date - first).num_days()).ok()?;
        let line = LoadLine {
            node,
            day,
            quantity,
        };
        (day < days).then_some(line)
    });
    of_lines(factory, &lines.collect::<Vec<_>>(), days)
}

/// Names the sites with fewer items than the user wants.
///
/// The number of a preset means as many items as possible, so it gives no warning.
fn small_sites(
    settings: &GeneratedOrders,
    catalog: &Catalog,
    sold: &BTreeSet<NodeKey>,
    run: &RunSettings,
) -> Vec<String> {
    let preset = GeneratedOrders::new(run.start_preset.unwrap_or_default(), settings.sales_days);
    if settings.items == preset.items {
        return Vec::new();
    }
    let wanted = order_settings(settings).most_items();
    let wanted = usize::try_from(wanted).unwrap_or(usize::MAX);
    let mut warnings = Vec::new();
    for site in &catalog.sites {
        let items = sold.iter().filter(|node| node.site_location_id == site.id);
        let items = items.count();
        if (1..wanted).contains(&items) {
            let noun = if items == 1 { "item" } else { "items" };
            warnings.push(format!(
                "Site {} has only {items} {noun} for generated orders, not {wanted}.",
                site.number
            ));
        }
    }
    warnings
}

/// Names the policies that plan with fewer hours than the drawn orders need.
fn above_capacity(run: &RunSettings, loads: &[CenterLoad]) -> Vec<String> {
    let busiest = loads.first().and_then(|row| Some((row, row.load_pct?)));
    let Some((busiest, load)) = busiest else {
        return Vec::new();
    };
    let policies = run.policies.iter();
    let policies = policies.filter(|policy| policy.plan_capacity == Some(true));
    policies
        .filter_map(|policy| {
            let limit = policy.capacity_limit_pct.filter(|limit| *limit < load)?;
            Some(format!(
                "Policy {} plans only {} percent of the open hours, but the orders need {} \
                 percent at {}.",
                policy.name,
                limit.normalize(),
                load.normalize(),
                busiest.work_center
            ))
        })
        .collect()
}

/// Returns the open sales of a snapshot that are due in the simulated days.
///
/// Late sales and those of the extra days do not count for the stock.
pub(crate) fn simulated_sales(snapshot: &PlanningSnapshot, run: &RunSettings) -> Vec<ProfileSale> {
    let end = run.end_date().unwrap_or(NaiveDate::MAX);
    let sales = snapshot.demands.iter().filter(|row| {
        matches!(
            row.demand,
            DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_)
        ) && row.quantity > Decimal::ZERO
            && (run.start_date..end).contains(&row.need_date)
    });
    sales
        .map(|row| ProfileSale {
            node: NodeKey {
                item_id: row.node.item_id.clone(),
                site_location_id: row.node.site_location_id.clone(),
            },
            is_common: row.node.demand_pool_id == snapshot.common_pool_id,
            date: row.need_date,
            quantity: row.quantity,
        })
        .collect()
}
