//! The transaction in which a run reads its start, with its data sets in place of live tables.

use sim_core::settings::{DataSetChoice, GeneratedStock, OrdersFrom, RunSettings, StockFrom};
use sqlx::{PgPool, Postgres, Transaction};
use wamn_import::tables::{ORDERS, STOCK};
use wamn_mrp::extract::begin_read;

use crate::data_set::{self, FromBom, UsedDataSet};
use crate::{Error, problems, processors};

const INVENTORY: &str = "inventory";

pub(crate) struct StartRead {
    pub(crate) tx: Transaction<'static, Postgres>,
    /// The data sets of the run.
    pub(crate) sets: Vec<UsedDataSet>,
    /// What the run leaves out, for its warnings.
    pub(crate) facts: Vec<String>,
    /// Work orders of a data set that get the operations of the BOM.
    pub(crate) from_bom: FromBom,
}

/// What the begin of a read knows about its rows.
pub(crate) struct KnownStart {
    pub(crate) facts: Vec<String>,
    pub(crate) from_bom: FromBom,
}

impl StartRead {
    /// Takes the facts and the work orders of a data set.
    pub(crate) fn known(&mut self) -> KnownStart {
        KnownStart {
            facts: std::mem::take(&mut self.facts),
            from_bom: std::mem::take(&mut self.from_bom),
        }
    }
}

/// Begins the read of the start. In it, the name of a table means the rows that the run uses.
///
/// With the orders of a data set and no choice of the stock, this makes the choice.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) if a data set does not exist or does
/// not fit the catalog, and database failures.
pub(crate) async fn begin(pool: &PgPool, run: &mut RunSettings) -> Result<StartRead, Error> {
    load(open(pool, run).await?, run).await
}

pub(crate) async fn open(
    pool: &PgPool,
    run: &RunSettings,
) -> Result<Transaction<'static, Postgres>, Error> {
    if run.orders_data_set.is_some() || run.stock_data_set.is_some() {
        data_set::open(pool).await
    } else {
        Ok(begin_read(pool).await?)
    }
}

pub(crate) async fn load(
    mut tx: Transaction<'static, Postgres>,
    run: &mut RunSettings,
) -> Result<StartRead, Error> {
    if run.orders_data_set.is_none() && run.stock_data_set.is_none() {
        let facts = problems::left_out(&mut tx, run)
            .await?
            .into_iter()
            .collect();
        return Ok(StartRead {
            tx,
            sets: Vec::new(),
            facts,
            from_bom: FromBom::new(),
        });
    }
    // The large future stays on the heap, because most runs do not need it.
    Box::pin(begin_with_sets(tx, run)).await
}

async fn begin_with_sets(
    mut tx: Transaction<'static, Postgres>,
    run: &mut RunSettings,
) -> Result<StartRead, Error> {
    // Not every caller gets its settings from parse_settings.
    run.validate(processors())?;
    let mut orders = None;
    if let Some(choice) = &mut run.orders_data_set {
        let found = data_set::load(&mut tx, "orders", &choice.id).await?;
        // A user can write the ID in another form. All later comparisons use one form.
        choice.id.clone_from(&found.0.id);
        orders = Some(found);
    }
    if let Some((used, summary, _)) = &orders
        && run.stock_from.is_none()
    {
        // Otherwise the user gets invented stock beside the purchases of the set.
        if summary.has_stock && run.generated_stock.is_none() {
            run.stock_from = Some(StockFrom::DataSet);
            run.stock_data_set = Some(DataSetChoice {
                id: used.id.clone(),
            });
        } else {
            run.stock_from = Some(StockFrom::Generated);
            run.generated_stock
                .get_or_insert_with(GeneratedStock::default);
        }
    }
    let mut stock = None;
    if let Some(choice) = &mut run.stock_data_set {
        let found = data_set::load(&mut tx, "stock", &choice.id).await?;
        choice.id.clone_from(&found.0.id);
        stock = Some(found);
    }
    // After the next step, the names of the live tables mean the rows of the sets.
    let mut facts: Vec<String> = problems::left_out(&mut tx, run)
        .await?
        .into_iter()
        .collect();
    let mut hidden = Vec::new();
    if run.orders_from == OrdersFrom::DataSet {
        hidden.push(ORDERS);
    }
    if stock.is_some() {
        hidden.push(STOCK);
    }
    let tables = data_set::hide(&mut tx, &hidden).await?;
    let (mut sets, mut from_bom) = (Vec::new(), FromBom::new());
    for (used, summary, mut source) in orders.into_iter().chain(stock) {
        let is_orders = used.purpose == "orders";
        source
            .document
            .retain(|table, _| (table != INVENTORY) == is_orders);
        let (_, own, faults) = data_set::fill(&mut tx, &tables, &source).await?;
        if !faults.is_empty() {
            return Err(data_set::misfit(used.purpose, &faults));
        }
        from_bom.extend(own);
        let same = |choice: &Option<DataSetChoice>| {
            choice.as_ref().is_some_and(|choice| choice.id == used.id)
        };
        let (rest, is_used) = if is_orders {
            (
                summary.has_stock.then_some("stock"),
                same(&run.stock_data_set),
            )
        } else {
            (
                summary.has_orders.then_some("orders"),
                same(&run.orders_data_set),
            )
        };
        if let Some(rest) = rest.filter(|_| !is_used) {
            facts.push(format!(
                "The data set {} also has {rest}. The run does not use them.",
                used.name
            ));
        }
        sets.push(used);
    }
    Ok(StartRead {
        tx,
        sets,
        facts,
        from_bom,
    })
}
