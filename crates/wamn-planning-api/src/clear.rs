//! Deletes orders, all items or everything, so that a user can start again.
//!
//! Without `confirm` a request only returns what would go. One transaction deletes, and
//! after an error nothing is deleted. It first locks out imports, order actions and runs.

mod runs;
mod tables;

use std::collections::{BTreeMap, BTreeSet};

use axum::{Json, extract::State, http::StatusCode};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use sqlx::{Arguments, AssertSqlSafe, PgConnection, PgPool, postgres::PgArguments};
use uuid::Uuid;

use crate::{
    actions::action,
    error::{Error, JsonBody},
    read::{Members, matching},
};
use runs::{Run, Simulations};

pub(crate) use runs::requested;
#[cfg(feature = "test-util")]
pub use tables::clear_groups;

/// Most IDs of one selection. A filter has no limit.
const MAX_IDS: usize = 1000;
/// Most numbers of products in an answer.
const SHOWN_ITEMS: usize = 100;

/// Numbers of rows by the names of [COUNTS].
type Counts = BTreeMap<String, i64>;

/// Each name of an answer with its rows.
const COUNTS: [(&str, &str); 22] = [
    ("sales_orders", "sales_order"),
    ("forecasts", "demand_forecast"),
    ("purchase_orders", "purchase_order"),
    ("work_orders", "work_order"),
    ("transfer_orders", "transfer_order"),
    ("firm_orders", "mrp_firm_planned_order"),
    ("receipts", "receipt"),
    ("production_records", "production_execution"),
    ("reservations", "allocation_line"),
    ("stock", "inventory WHERE work_order_operation_id IS NULL"),
    (
        "stock_in_process",
        "inventory WHERE work_order_operation_id IS NOT NULL",
    ),
    ("lots", "lot"),
    ("mrp_runs", "mrp_run"),
    ("schedules", "sched_run"),
    ("simulations", "sim_run"),
    ("items", "item"),
    ("boms", "bom"),
    ("sites", "location WHERE id = site_location_id"),
    ("work_centers", "work_center"),
    ("customers", "customer"),
    ("vendors", "vendor"),
    ("data_sets", "sim_data_set"),
];

/// What stays after a clear of all items.
const BASE_COUNTS: [&str; 5] = ["sites", "work_centers", "customers", "vendors", "data_sets"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Orders,
    Items,
    AllItems,
    Everything,
}

/// A group of rows that a clear of orders can delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Type {
    Sales,
    Forecast,
    Purchase,
    Work,
    Transfer,
    Firm,
    /// All stock and all lots, and not only those of the deleted orders.
    Stock,
}

impl Type {
    /// Returns its name in `clear_order` and its rows with the column `id`.
    fn rows(self) -> (&'static str, &'static str) {
        match self {
            Self::Sales => ("sales", "sales_order"),
            Self::Forecast => ("forecast", "demand_forecast"),
            Self::Purchase => ("purchase", "purchase_order"),
            Self::Work => ("work", "work_order"),
            Self::Transfer => ("transfer", "transfer_order"),
            Self::Firm => ("firm", "mrp_firm_planned_order"),
            // Stock has no selection of rows, so one row stands for all of it.
            Self::Stock => ("stock", "(SELECT uuidv7() AS id)"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    clear: Action,
    #[serde(default, deserialize_with = "present")]
    types: Option<Vec<Type>>,
    #[serde(default, deserialize_with = "present", rename = "type")]
    order_type: Option<Type>,
    #[serde(default, deserialize_with = "present")]
    ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    filters: Option<Members>,
    #[serde(default, deserialize_with = "present")]
    simulations: Option<bool>,
    #[serde(default)]
    stop_runs: bool,
    #[serde(default, deserialize_with = "present")]
    stop_run_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    expected: Option<Counts>,
    #[serde(default)]
    confirm: bool,
}

// An omitted key is optional. An explicit null could widen the clear, so it is an error.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(de: D) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

/// The runs in progress that the user agreed to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stop {
    None,
    All,
    /// Only these. An ID of a run that has ended does nothing.
    Only(BTreeSet<Uuid>),
}

impl Stop {
    fn new(stop_runs: bool, ids: Option<&[String]>) -> Result<Self, Error> {
        match (stop_runs, ids) {
            (false, None) => Ok(Self::None),
            (true, None) => Ok(Self::All),
            (false, Some(_)) => Err(invalid("Send stop_run_ids only together with stop_runs.")),
            (true, Some(ids)) => ids
                .iter()
                .map(|id| Uuid::parse_str(id).map_err(|_| Error::bad_request()))
                .collect::<Result<_, _>>()
                .map(Self::Only),
        }
    }

    fn permits(&self, run: &Run) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Only(ids) => ids.contains(&run.id()),
        }
    }
}

/// What a clear deletes. Everything after the checks of a request works on this.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    Orders {
        orders: Orders,
        simulations: bool,
    },
    /// These items and all items that are made with them.
    Items(Selection),
    AllItems,
    Everything,
}

/// The orders of one request.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Orders {
    /// Every row of these types.
    Types(BTreeSet<Type>),
    Selected(Type, Selection),
}

/// Some rows of one table.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selection {
    Ids(Vec<Uuid>),
    /// The rows that the page of the table shows with these filters.
    Matching(BTreeMap<String, Value>),
}

impl Request {
    fn scope(self) -> Result<Scope, Error> {
        if let Some(expected) = &self.expected {
            let names: BTreeSet<_> = expected.keys().map(String::as_str).collect();
            if names != COUNTS.iter().map(|(name, _)| *name).collect() {
                return Err(Error::bad_request());
            }
        }
        match self.clear {
            Action::Orders => self.orders(),
            Action::Items => {
                if self.types.is_some() || self.order_type.is_some() || self.simulations.is_some() {
                    return Err(invalid("types, type and simulations are only for orders."));
                }
                match (self.ids, self.filters) {
                    (Some(ids), None) => Ok(Scope::Items(Selection::Ids(unique(&ids)?))),
                    (None, Some(filters)) => Ok(Scope::Items(filtered(
                        filters,
                        "Use at least one filter, or use all_items.",
                    )?)),
                    _ => Err(invalid("Name the item IDs or filters, or use all_items.")),
                }
            }
            Action::AllItems | Action::Everything
                if self.types.is_some()
                    || self.order_type.is_some()
                    || self.ids.is_some()
                    || self.filters.is_some()
                    || self.simulations.is_some() =>
            {
                Err(invalid(
                    "all_items and everything take no types, type, ids, filters or simulations.",
                ))
            }
            Action::AllItems => Ok(Scope::AllItems),
            Action::Everything => Ok(Scope::Everything),
        }
    }

    fn orders(self) -> Result<Scope, Error> {
        let orders = match (self.types, self.order_type, self.ids, self.filters) {
            (Some(types), None, None, None) => {
                if types.is_empty() {
                    return Err(Error::bad_request());
                }
                Orders::Types(types.into_iter().collect())
            }
            (None, Some(Type::Stock), ..) => {
                return Err(invalid(
                    "Stock has no selection. Name it in types to delete all of it.",
                ));
            }
            (None, Some(order_type), Some(ids), None) => {
                Orders::Selected(order_type, Selection::Ids(unique(&ids)?))
            }
            (None, Some(order_type), None, Some(filters)) => {
                let message = "Use at least one filter, or name the type in types.";
                Orders::Selected(order_type, filtered(filters, message)?)
            }
            _ => {
                return Err(invalid(
                    "Name the order types, or one type with ids or filters.",
                ));
            }
        };
        Ok(Scope::Orders {
            orders,
            simulations: self.simulations.unwrap_or(false),
        })
    }
}

/// Reads the filters of a selection. The page of a table shows all rows without a filter.
fn filtered(filters: Members, message: &str) -> Result<Selection, Error> {
    let filters = filters.filters()?;
    if filters.is_empty() {
        return Err(invalid(message));
    }
    Ok(Selection::Matching(filters))
}

/// Reads the IDs of a selection. A repeated ID counts once.
fn unique(ids: &[String]) -> Result<Vec<Uuid>, Error> {
    let ids = ids.iter().map(|id| Uuid::parse_str(id));
    let ids: BTreeSet<Uuid> = ids
        .collect::<Result<_, _>>()
        .map_err(|_| Error::bad_request())?;
    if ids.is_empty() {
        return Err(Error::bad_request());
    }
    if ids.len() > MAX_IDS {
        return Err(invalid("Send at most 1,000 distinct IDs."));
    }
    Ok(ids.into_iter().collect())
}

fn invalid(message: &str) -> Error {
    Error::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

fn conflict(message: impl Into<String>, details: Value) -> Error {
    Error::with_details(StatusCode::CONFLICT, message, details)
}

impl Scope {
    /// Whether the simulations go too.
    fn simulations(&self) -> bool {
        match self {
            Self::Orders { simulations, .. } => *simulations,
            Self::Items(_) | Self::AllItems | Self::Everything => true,
        }
    }

    /// Whether the clear deletes rows of a selection, which can be empty.
    fn is_selection(&self) -> bool {
        matches!(self, Self::Orders { .. } | Self::Items(_))
    }

    /// The simulations that this clear must stop before it starts.
    fn stops(&self) -> Simulations {
        if self.simulations() {
            Simulations::All
        } else {
            Simulations::Reading
        }
    }
}

/// The rows that go and the rows that stay.
#[derive(Debug)]
struct Extent {
    goes: Counts,
    stays: Counts,
    /// Items that go because they are made with a selected item. Only for selected items.
    by_bom: Option<Vec<String>>,
}

impl Extent {
    async fn read(db: &mut PgConnection, scope: &Scope) -> Result<Self, Error> {
        let mut stays = totals(db).await?;
        let mut by_bom = None;
        let mut goes = match scope {
            Scope::Orders {
                orders,
                simulations,
            } => {
                let found = select(db, orders).await?;
                order_counts(db, &stays, found, *simulations).await?
            }
            Scope::Items(selection) => {
                let found = select_items(db, selection).await?;
                by_bom = Some(
                    sqlx::query_scalar(
                        "SELECT i.number FROM item i JOIN clear_item c USING (id)
                         WHERE NOT c.selected ORDER BY i.number",
                    )
                    .persistent(false)
                    .fetch_all(&mut *db)
                    .await?,
                );
                let mut goes = order_counts(db, &stays, found, true).await?;
                let boms = sqlx::query_scalar("SELECT count(*) FROM clear_bom")
                    .persistent(false)
                    .fetch_one(db)
                    .await?;
                goes.insert("boms".into(), boms);
                goes
            }
            Scope::AllItems | Scope::Everything => stays.clone(),
        };
        if *scope == Scope::AllItems {
            for name in BASE_COUNTS {
                goes.insert(name.to_owned(), 0);
            }
        }
        for (name, count) in &mut stays {
            *count -= goes[name];
        }
        Ok(Self {
            goes,
            stays,
            by_bom,
        })
    }

    fn is_empty(&self) -> bool {
        self.goes.values().all(|count| *count == 0)
    }

    fn answer(&self, done: bool, runs: &[Run]) -> Value {
        let mut answer = json!({"done": done, "goes": self.goes, "stays": self.stays,
               "runs": runs::describe(runs)});
        if let Some(items) = &self.by_bom {
            let shown = &items[..items.len().min(SHOWN_ITEMS)];
            answer["items_by_bom"] = json!({"total": items.len(), "numbers": shown});
        }
        answer
    }
}

async fn totals(db: &mut PgConnection) -> Result<Counts, Error> {
    let counts = COUNTS.map(|(name, rows)| format!("SELECT '{name}', count(*) FROM {rows}"));
    let counts = sqlx::query_as(AssertSqlSafe(counts.join(" UNION ALL ")))
        .fetch_all(db)
        .await?;
    Ok(counts.into_iter().collect())
}

/// Makes the empty selection. Its tables end with the transaction.
async fn begin_selection(db: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::raw_sql(
        "CREATE TEMP TABLE clear_order (type text, id uuid, PRIMARY KEY (type, id)) ON COMMIT DROP;
         CREATE TEMP TABLE clear_item (id uuid PRIMARY KEY, selected boolean) ON COMMIT DROP",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Fills the temporary tables with everything that goes.
///
/// Returns whether there is something to clear. A clear of complete types always has the plans.
async fn select(db: &mut PgConnection, orders: &Orders) -> Result<bool, Error> {
    begin_selection(db).await?;
    let into = |name: &str| format!("clear_order SELECT '{name}', id");
    let found = match orders {
        Orders::Types(types) => {
            for (name, rows) in types.iter().map(|order_type| order_type.rows()) {
                insert(db, &into(name), rows, PgArguments::default()).await?;
            }
            true
        }
        Orders::Selected(order_type, selection) => {
            let (name, table) = order_type.rows();
            insert_selected(db, &into(name), table, selection).await?
        }
    };
    sqlx::raw_sql(include_str!("clear/select.sql"))
        .execute(db)
        .await?;
    Ok(found)
}

/// Selects the items, the products made with them, their BOMs and every order with one of them.
async fn select_items(db: &mut PgConnection, selection: &Selection) -> Result<bool, Error> {
    begin_selection(db).await?;
    let found = insert_selected(db, "clear_item SELECT id, true", "item", selection).await?;
    for sql in [
        include_str!("clear/select_items.sql"),
        include_str!("clear/select.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&mut *db).await?;
    }
    Ok(found)
}

/// Adds the selected rows of a table and returns whether there is one.
async fn insert_selected(
    db: &mut PgConnection,
    into: &str,
    table: &str,
    selection: &Selection,
) -> Result<bool, Error> {
    let (rows, args) = match selection {
        Selection::Ids(ids) => {
            refuse_unknown(db, table, ids).await?;
            let mut args = PgArguments::default();
            args.add(ids).map_err(Error::from_source)?;
            (format!("{table} WHERE id = ANY($1)"), args)
        }
        Selection::Matching(filters) => matching(db, table, filters.clone()).await?,
    };
    Ok(insert(db, into, &rows, args).await? > 0)
}

/// Adds the IDs of these rows to the selection and returns their number.
async fn insert(
    db: &mut PgConnection,
    into: &str,
    rows: &str,
    args: PgArguments,
) -> sqlx::Result<u64> {
    let sql = format!("INSERT INTO {into} FROM {rows}");
    // The name of a temporary table means another table in the next request.
    let inserted = sqlx::query_with(AssertSqlSafe(sql), args)
        .persistent(false)
        .execute(db)
        .await?;
    Ok(inserted.rows_affected())
}

/// Refuses a selection with an ID that no row has.
async fn refuse_unknown(db: &mut PgConnection, table: &str, ids: &[Uuid]) -> Result<(), Error> {
    let sql = format!(
        "SELECT id FROM unnest($1::uuid[]) id
         WHERE NOT EXISTS (SELECT FROM {table} t WHERE t.id = id.id) ORDER BY id"
    );
    let unknown: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(db)
        .await?;
    if unknown.is_empty() {
        return Ok(());
    }
    let verb = if unknown.len() == 1 { "does" } else { "do" };
    let ids: Vec<_> = unknown.iter().map(Uuid::to_string).collect();
    Err(Error::with_details(
        StatusCode::NOT_FOUND,
        format!(
            "{} of the selected rows {verb} not exist. Nothing was deleted.",
            ids.len()
        ),
        json!({"ids": ids}),
    ))
}

/// Counts the selected orders and the plans, which always go with them.
async fn order_counts(
    db: &mut PgConnection,
    totals: &Counts,
    found: bool,
    simulations: bool,
) -> sqlx::Result<Counts> {
    let mut goes: Counts = totals.keys().map(|name| (name.clone(), 0)).collect();
    if !found {
        return Ok(goes);
    }
    // The name of a temporary table means another table in the next request.
    let selected: Vec<(String, i64)> = sqlx::query_as(include_str!("clear/count.sql"))
        .persistent(false)
        .fetch_all(db)
        .await?;
    goes.extend(selected);
    let runs = ["mrp_runs", "schedules"].into_iter();
    for name in runs.chain(simulations.then_some("simulations")) {
        goes.insert(name.to_owned(), totals[name]);
    }
    Ok(goes)
}

pub(crate) async fn post(
    State(pool): State<PgPool>,
    JsonBody(request): JsonBody<Request>,
) -> Result<Json<Value>, Error> {
    let confirm = request.confirm;
    let stop = Stop::new(request.stop_runs, request.stop_run_ids.as_deref())?;
    let expected = request.expected.clone();
    let scope = request.scope()?;
    let answer = if confirm {
        // A client that disconnects must not stop it between its steps.
        action(async move { clear(&pool, &scope, &stop, expected).await }).await?
    } else {
        preview(&pool, &scope).await?
    };
    Ok(Json(answer))
}

/// Counts with the code of the clear, but without its locks. It changes no row.
async fn preview(pool: &PgPool, scope: &Scope) -> Result<Value, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .await?;
    let extent = Extent::read(&mut tx, scope).await?;
    let runs = runs::in_progress(&mut tx, scope.stops()).await?;
    tx.rollback().await?;
    Ok(extent.answer(false, &runs))
}

async fn clear(
    pool: &PgPool,
    scope: &Scope,
    stop: &Stop,
    expected: Option<Counts>,
) -> Result<Value, Error> {
    // This part holds no lock, so a refusal is fast and blocks nobody.
    runs::end_lost(pool).await?;
    let mut runs = runs::in_progress(&mut *pool.acquire().await?, scope.stops()).await?;
    refuse(&runs, scope, stop)?;
    if !runs.is_empty() && scope.is_selection() {
        // Unknown IDs and filters without a match must not stop a run.
        let mut tx = pool.begin().await?;
        let extent = Extent::read(&mut tx, scope).await?;
        tx.rollback().await?;
        if extent.is_empty() {
            return Ok(extent.answer(true, &[]));
        }
    }
    runs::stop_simulations(pool, &runs).await?;

    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    if let Err(error) = lock(&mut tx, scope).await {
        tx.rollback().await?;
        if error.as_database_error().and_then(|e| e.code()).as_deref() != Some("55P03") {
            return Err(error.into());
        }
        let runs = runs::in_progress(&mut *pool.acquire().await?, scope.stops()).await?;
        if runs.is_empty() {
            return Err(error.into());
        }
        return Err(conflict(
            "A run still uses the data. Try again in a moment. Nothing was deleted.",
            json!({"runs": runs::describe(&runs)}),
        ));
    }
    // From here on, no run can start, store or publish.
    let mut stops = scope.stops();
    if !scope.simulations() {
        stops = Simulations::None;
    }
    let started = runs::in_progress(&mut tx, stops).await?;
    refuse(&started, scope, stop)?;
    runs::add(&mut runs, started);
    let extent = Extent::read(&mut tx, scope).await?;
    if let Some(expected) = expected
        && extent
            .goes
            .iter()
            .any(|(name, count)| *count > expected[name])
    {
        let mut details = extent.answer(false, &runs);
        if let Some(details) = details.as_object_mut() {
            details.remove("done");
        }
        return Err(conflict(
            "The data changed after the preview. Nothing was deleted.",
            details,
        ));
    }
    // Filters without a match delete nothing. The plans then stay published.
    if scope.is_selection() && extent.is_empty() {
        tx.rollback().await?;
        return Ok(extent.answer(true, &[]));
    }
    delete(&mut tx, scope).await?;
    tx.commit().await?;
    if scope.is_selection() {
        // The deleted rows are still in the statistics of the next query.
        if let Err(error) = sqlx::query(AssertSqlSafe(tables::analyze_rows()))
            .execute(pool)
            .await
        {
            eprintln!("ANALYZE failed after a clear: {error}");
        }
    }
    Ok(extent.answer(true, &runs))
}

/// Refuses a clear while a run is in progress that it must not stop. The answer has all runs.
fn refuse(runs: &[Run], scope: &Scope, stop: &Stop) -> Result<(), Error> {
    if runs.iter().all(|run| stop.permits(run)) {
        return Ok(());
    }
    let message = match runs {
        runs if !scope.simulations() && runs.iter().all(Run::is_simulation) => {
            "A simulation still reads its data. Try again in a moment, or send stop_runs. \
             Nothing was deleted."
                .to_owned()
        }
        [_] => "1 run is in progress. Wait for its end, or send stop_runs. Nothing was deleted."
            .to_owned(),
        runs => format!(
            "{} runs are in progress. Wait for their end, or send stop_runs. Nothing was deleted.",
            runs.len()
        ),
    };
    Err(conflict(message, json!({"runs": runs::describe(runs)})))
}

/// Takes every lock of the clear. The order is the one of all other writers.
async fn lock(db: &mut PgConnection, scope: &Scope) -> sqlx::Result<()> {
    // No request waits for ever.
    sqlx::query("SET LOCAL lock_timeout = '10s'")
        .execute(&mut *db)
        .await?;
    // No import and no edit of the catalog works at the same time.
    wamn_import::lock(db).await?;
    // A higher firming number makes a late run end as stale.
    let mut locks = vec![
        "UPDATE mrp_planning_control SET authoritative_run_id = NULL,
                last_firming_seq = last_firming_seq + 1 WHERE singleton_key",
        "UPDATE sched_planning_control SET authoritative_run_id = NULL WHERE singleton_key",
        // Each write of a run starts with its row, and each read of start data shares the
        // first of these locks. TRUNCATE is not safe for a transaction with an older state.
        "LOCK TABLE mrp_run IN ACCESS EXCLUSIVE MODE",
        "LOCK TABLE sched_run IN ACCESS EXCLUSIVE MODE",
    ];
    if scope.simulations() {
        locks.push("LOCK TABLE sim_run IN ACCESS EXCLUSIVE MODE");
    }
    match scope {
        Scope::Orders { .. } => {}
        // The calculation of the standard costs takes this table first.
        Scope::Items(_) | Scope::AllItems | Scope::Everything => {
            locks.push("LOCK TABLE item_source IN ACCESS EXCLUSIVE MODE");
        }
    }
    for lock in locks {
        sqlx::query(lock).execute(&mut *db).await?;
    }
    Ok(())
}

async fn delete(db: &mut PgConnection, scope: &Scope) -> sqlx::Result<()> {
    let groups = match scope {
        Scope::Orders {
            simulations: false, ..
        } => tables::PLANS,
        Scope::Orders {
            simulations: true, ..
        }
        | Scope::Items(_) => tables::WITH_SIMULATIONS,
        Scope::AllItems => tables::WITH_ITEMS,
        Scope::Everything => tables::EVERYTHING,
    };
    if scope.is_selection() {
        // The firm orders that stay need two dates of the runs.
        sqlx::query(include_str!("clear/keep_dates.sql"))
            .execute(&mut *db)
            .await?;
    }
    sqlx::query(AssertSqlSafe(tables::truncate(groups)))
        .execute(&mut *db)
        .await?;
    // The control rows name the tables of these headers, so TRUNCATE is not possible here.
    for sql in ["DELETE FROM sched_run", "DELETE FROM mrp_run"] {
        sqlx::query(sql).execute(&mut *db).await?;
    }
    let rest = match scope {
        Scope::Orders { .. } => include_str!("clear/delete.sql"),
        Scope::Items(_) => concat!(
            include_str!("clear/delete.sql"),
            include_str!("clear/delete_items.sql")
        ),
        Scope::AllItems => return Ok(()),
        Scope::Everything => include_str!("clear/reset.sql"),
    };
    sqlx::raw_sql(rest).execute(db).await?;
    Ok(())
}
