//! What the check tells about the orders, the forecasts and the stock of a run.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{ExtKey, NodeKey};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Serialize, Serializer};
use sim_core::settings::{GeneratedOrders, GeneratedStock, OrdersFrom, StockFrom};

use crate::CompleteSettings;
use crate::generate::load::CenterLoad;
use crate::generate::stock::items_without_stock;
use crate::given;
use crate::start::{Measured, ReadStart};

/// One part of this number of items has the largest volume.
const TOP_ITEMS: usize = 5;

/// The identifier and the name of a data set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DataSetName {
    /// Identifier for the settings.
    pub id: String,
    /// Name at the start.
    pub name: String,
}

/// The sales orders of a run. The numbers are absent while an error prevents them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedOrders {
    /// The source of the orders.
    pub from: OrdersFrom,
    /// The values of the generator. Absent for live orders.
    pub values: Option<GeneratedOrders>,
    /// The data set, if it comes from one.
    pub data_set: Option<DataSetName>,
    /// Sales lines and releases that the run reads.
    pub rows: Option<usize>,
    /// Sites with a sale.
    pub sites: Option<usize>,
    /// Sales orders, with those before and after the counted days.
    pub orders: Option<usize>,
    /// Sales lines, with those before and after the counted days.
    pub lines: Option<usize>,
    /// Sales lines with a need date in the counted days.
    pub lines_due_in_counted_days: Option<usize>,
    /// Sales lines with a need date before the start.
    pub lines_before_start: Option<usize>,
    /// Sales lines with a need date after the last extra day.
    pub lines_after_run: Option<usize>,
    /// Sold items. An item counts once for each site.
    pub items: Option<usize>,
    /// The first need date.
    pub first_need_date: Option<NaiveDate>,
    /// The last need date.
    pub last_need_date: Option<NaiveDate>,
    /// The smallest quantity of a line in base units.
    #[serde(serialize_with = "quantity")]
    pub min_quantity: Option<Decimal>,
    /// The largest quantity of a line in base units.
    #[serde(serialize_with = "quantity")]
    pub max_quantity: Option<Decimal>,
    /// Share of the largest fifth of the items in the volume, in percent.
    #[serde(serialize_with = "one_place")]
    pub top_items_pct: Option<Decimal>,
    /// The hours that these sales need.
    pub load: Option<CheckedLoad>,
}

/// The load of all work centers for the sales that are due in the counted days.
///
/// Generated orders have it for the days of their settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedLoad {
    /// The load of the busiest work center in percent.
    #[serde(serialize_with = "one_place")]
    pub highest_pct: Option<Decimal>,
    /// The work centers, the highest load first.
    pub work_centers: Vec<CheckedCenter>,
}

/// The load of one work center. All numbers have one decimal place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedCenter {
    /// Number of the work center.
    pub work_center: String,
    /// Name of the work center.
    pub name: String,
    /// Number of the site.
    pub site: String,
    /// Hours of run time.
    #[serde(serialize_with = "one_place")]
    pub run_hours: Option<Decimal>,
    /// Hours of setup time.
    #[serde(serialize_with = "one_place")]
    pub setup_hours: Option<Decimal>,
    /// Normal open hours.
    #[serde(serialize_with = "one_place")]
    pub open_hours: Option<Decimal>,
    /// Run and setup hours in percent of the open hours. Absent without open hours.
    #[serde(serialize_with = "one_place")]
    pub load_pct: Option<Decimal>,
    /// Highest average of six weeks in a row.
    #[serde(serialize_with = "one_place")]
    pub top_6_weeks_pct: Option<Decimal>,
    /// Highest average of two weeks in a row.
    #[serde(serialize_with = "one_place")]
    pub top_2_weeks_pct: Option<Decimal>,
}

/// The forecasts of a run. The numbers are absent while an error prevents them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedForecasts {
    /// `live` or `none`. Generated orders have no forecast.
    pub from: &'static str,
    /// The values of a generator. Always absent, because no generator makes forecasts yet.
    pub values: Option<String>,
    /// The data set, if it comes from one.
    pub data_set: Option<DataSetName>,
    /// Forecast rows of the scenarios that the policies use.
    pub rows: Option<usize>,
    /// The first date.
    pub first_date: Option<NaiveDate>,
    /// The last date.
    pub last_date: Option<NaiveDate>,
}

/// The opening stock of a run. The numbers are absent while an error prevents them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedStock {
    /// The source of the stock.
    pub from: StockFrom,
    /// The values of the generator. Absent for another stock.
    pub values: Option<GeneratedStock>,
    /// The data set, if it comes from one.
    pub data_set: Option<DataSetName>,
    /// Items at a site and in a demand pool with units.
    pub rows: Option<usize>,
    /// Items with units. An item counts once for each site.
    pub items: Option<usize>,
    /// Items that the sales need and MRP plans, but that have no unit. An item counts once
    /// for each site.
    pub items_without_stock: Option<usize>,
    /// Value at standard cost.
    #[serde(serialize_with = "quantity")]
    pub value: Option<Decimal>,
}

fn quantity<S: Serializer>(value: &Option<Decimal>, serializer: S) -> Result<S::Ok, S::Error> {
    value
        .map(|n| n.normalize().to_string())
        .serialize(serializer)
}

fn one_place<S: Serializer>(value: &Option<Decimal>, serializer: S) -> Result<S::Ok, S::Error> {
    value.map(|n| format!("{n:.1}")).serialize(serializer)
}

/// The three answers of a check about the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartAnswer {
    pub(crate) orders: CheckedOrders,
    pub(crate) forecasts: CheckedForecasts,
    pub(crate) stock: CheckedStock,
}

/// One sales line or release of the run.
struct Sale<'a> {
    order: Option<&'a ExtKey>,
    line: &'a ExtKey,
    node: NodeKey,
    date: NaiveDate,
    quantity: Decimal,
}

impl StartAnswer {
    /// Returns the choices without a number.
    pub(crate) fn new(settings: &CompleteSettings) -> Self {
        let run = &settings.run;
        let set = |purpose| {
            let mut sets = settings.data_sets.iter();
            let set = sets.find(|set| set.purpose == purpose)?;
            Some(DataSetName {
                id: set.id.clone(),
                name: set.name.clone(),
            })
        };
        Self {
            orders: CheckedOrders {
                from: run.orders_from,
                values: run.generated_orders.clone(),
                data_set: set("orders"),
                rows: None,
                sites: None,
                orders: None,
                lines: None,
                lines_due_in_counted_days: None,
                lines_before_start: None,
                lines_after_run: None,
                items: None,
                first_need_date: None,
                last_need_date: None,
                min_quantity: None,
                max_quantity: None,
                top_items_pct: None,
                load: None,
            },
            forecasts: CheckedForecasts {
                from: match run.orders_from {
                    OrdersFrom::Live => "live",
                    OrdersFrom::Generated => "none",
                    OrdersFrom::DataSet => "data_set",
                },
                values: None,
                data_set: set("orders"),
                rows: None,
                first_date: None,
                last_date: None,
            },
            stock: CheckedStock {
                from: run.effective_stock_from(),
                values: run.generated_stock.clone(),
                data_set: set("stock"),
                rows: None,
                items: None,
                items_without_stock: None,
                value: None,
            },
        }
    }

    /// Adds the numbers of the start data.
    pub(crate) fn measure(&mut self, read: &ReadStart) {
        self.count_sales(read);
        self.count_forecasts(read);
        self.count_stock(read);
    }

    fn count_sales(&mut self, read: &ReadStart) {
        let run = &read.data.settings;
        let sales = sales(read);
        let answer = &mut self.orders;
        let count = |wanted: &dyn Fn(NaiveDate) -> bool| {
            let lines = sales.iter().filter(|sale| wanted(sale.date));
            lines.map(|sale| sale.line).collect::<BTreeSet<_>>().len()
        };
        let counted = run.counted_from().zip(run.end_date());
        answer.rows = Some(sales.len());
        answer.lines = Some(count(&|_| true));
        answer.lines_due_in_counted_days =
            counted.map(|(from, end)| count(&|date| (from..end).contains(&date)));
        answer.lines_before_start = Some(count(&|date| date < run.start_date));
        answer.lines_after_run = run.last_date().map(|last| count(&|date| date >= last));
        let orders: BTreeSet<_> = sales.iter().filter_map(|sale| sale.order).collect();
        answer.orders = Some(orders.len());
        let items: BTreeSet<_> = sales.iter().map(|sale| &sale.node).collect();
        answer.items = Some(items.len());
        let sites: BTreeSet<_> = items.iter().map(|node| &node.site_location_id).collect();
        answer.sites = Some(sites.len());
        answer.first_need_date = sales.iter().map(|sale| sale.date).min();
        answer.last_need_date = sales.iter().map(|sale| sale.date).max();
        answer.min_quantity = sales.iter().map(|sale| sale.quantity).min();
        answer.max_quantity = sales.iter().map(|sale| sale.quantity).max();
        // Generated orders have one part whose days are those of the settings.
        let days = match &read.orders {
            Some(orders) => Some(orders.main),
            None => run.counted_from().map(|from| (from, run.days)),
        };
        let Some((first, days)) = days else {
            return;
        };
        let end = first.checked_add_days(chrono::Days::new(days.into()));
        let due = |sale: &&Sale<'_>| sale.date >= first && end.is_none_or(|end| sale.date < end);
        answer.top_items_pct = top_items(sales.iter().filter(due));
        if let Some(Measured { factory, .. }) = &read.measured {
            let rows = sales.iter();
            let rows = rows.map(|sale| (sale.node.clone(), sale.date, sale.quantity));
            let loads = given::load_of(factory, rows, (first, days)).ok();
            answer.load = loads.map(load);
        }
    }

    fn count_forecasts(&mut self, read: &ReadStart) {
        let rows = read.data.bases.iter().flat_map(|base| &base.forecasts);
        // Two policies can use one scenario.
        let rows: BTreeMap<_, _> = rows.map(|row| (&row.demand, row.need_date)).collect();
        let answer = &mut self.forecasts;
        answer.rows = Some(rows.len());
        answer.first_date = rows.values().min().copied();
        answer.last_date = rows.values().max().copied();
    }

    fn count_stock(&mut self, read: &ReadStart) {
        let Some(base) = read.data.bases.first() else {
            return;
        };
        let rows = base.opening.stock.iter();
        let rows = rows.filter(|(_, units)| *units > Decimal::ZERO);
        let answer = &mut self.stock;
        answer.rows = Some(rows.clone().count());
        let items: BTreeSet<_> = rows
            .map(|(node, _)| NodeKey {
                item_id: node.item_id.clone(),
                site_location_id: node.site_location_id.clone(),
            })
            .collect();
        answer.items = Some(items.len());
        answer.value = read.data.basis.stock_value(&base.opening.stock).ok();
        if let Some(Measured { factory, profile }) = &read.measured {
            let missing = items_without_stock(factory, &base.snapshot, profile, &items);
            answer.items_without_stock = missing.ok();
        }
    }
}

fn sales(read: &ReadStart) -> Vec<Sale<'_>> {
    let owners = &read.data.owners;
    let order = |line: &ExtKey| owners.get(line).map(|owner| &owner.sales_order_id);
    if let Some(orders) = &read.orders {
        let rows = orders.sales.iter().zip(&orders.lines);
        return rows
            .map(|(sale, line)| Sale {
                order: order(line),
                line,
                node: given::node_of(sale),
                date: sale.need_date,
                quantity: sale.quantity,
            })
            .collect();
    }
    let rows = read.data.bases.first().into_iter();
    let rows = rows.flat_map(|base| &base.opening.sales);
    let rows = rows.filter(|sale| sale.quantity > Decimal::ZERO);
    rows.map(|sale| Sale {
        order: order(&sale.line),
        line: &sale.line,
        node: NodeKey {
            item_id: sale.node.item_id.clone(),
            site_location_id: sale.node.site_location_id.clone(),
        },
        date: sale.need_date,
        quantity: sale.quantity,
    })
    .collect()
}

/// Returns the share of the largest fifth of the items in the volume.
fn top_items<'a>(sales: impl Iterator<Item = &'a Sale<'a>>) -> Option<Decimal> {
    let mut volumes = BTreeMap::<&NodeKey, Decimal>::new();
    for sale in sales {
        let volume = volumes.entry(&sale.node).or_default();
        *volume = volume.checked_add(sale.quantity)?;
    }
    let mut volumes: Vec<_> = volumes.into_values().collect();
    volumes.sort_by(|a, b| b.cmp(a));
    let count = ((volumes.len() + TOP_ITEMS / 2) / TOP_ITEMS).max(1);
    let sum = |rows: &[Decimal]| {
        rows.iter()
            .try_fold(Decimal::ZERO, |sum, volume| sum.checked_add(*volume))
    };
    let top = sum(&volumes[..count.min(volumes.len())])?;
    let share = top.checked_mul(Decimal::ONE_HUNDRED)?;
    let share = share.checked_div(sum(&volumes)?)?;
    Some(share.round_dp_with_strategy(1, RoundingStrategy::MidpointAwayFromZero))
}

fn load(rows: Vec<CenterLoad>) -> CheckedLoad {
    CheckedLoad {
        highest_pct: rows.iter().filter_map(|row| row.load_pct).max(),
        work_centers: rows
            .into_iter()
            .map(|row| CheckedCenter {
                work_center: row.work_center,
                name: row.name,
                site: row.site,
                run_hours: Some(row.run_hours),
                setup_hours: Some(row.setup_hours),
                open_hours: Some(row.open_hours),
                load_pct: row.load_pct,
                top_6_weeks_pct: row.top_6_weeks_pct,
                top_2_weeks_pct: row.top_2_weeks_pct,
            })
            .collect(),
    }
}
