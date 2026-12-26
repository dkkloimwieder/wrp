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
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use crate::{
    actions::action,
    error::{Error, JsonBody},
    import,
};
use runs::{Run, Simulations};

pub(crate) use runs::requested;
#[cfg(feature = "test-util")]
pub use tables::clear_groups;

/// Numbers of rows by the names of [COUNTS].
type Counts = BTreeMap<String, i64>;

/// Each name of an answer with its rows.
const COUNTS: [(&str, &str); 21] = [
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
];

/// What stays after a clear of all items.
const BASE_COUNTS: [&str; 4] = ["sites", "work_centers", "customers", "vendors"];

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
    /// Adds all its rows to the temporary table `clear_order`.
    fn select_all(self) -> &'static str {
        match self {
            Self::Sales => "INSERT INTO clear_order SELECT 'sales', id FROM sales_order",
            Self::Forecast => "INSERT INTO clear_order SELECT 'forecast', id FROM demand_forecast",
            Self::Purchase => "INSERT INTO clear_order SELECT 'purchase', id FROM purchase_order",
            Self::Work => "INSERT INTO clear_order SELECT 'work', id FROM work_order",
            Self::Transfer => "INSERT INTO clear_order SELECT 'transfer', id FROM transfer_order",
            Self::Firm => "INSERT INTO clear_order SELECT 'firm', id FROM mrp_firm_planned_order",
            // Stock has no selection of rows, so one row stands for all of it.
            Self::Stock => "INSERT INTO clear_order VALUES ('stock', uuidv7())",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    clear: Action,
    #[serde(default, deserialize_with = "present")]
    types: Option<Vec<Type>>,
    #[serde(default, deserialize_with = "present")]
    simulations: Option<bool>,
    #[serde(default)]
    stop_runs: bool,
    #[serde(default, deserialize_with = "present")]
    expected: Option<Counts>,
    #[serde(default)]
    confirm: bool,
}

// An omitted key is optional. An explicit null could widen the clear, so it is an error.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(de: D) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

/// What a clear deletes. Everything after the checks of a request works on this.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    Orders {
        types: BTreeSet<Type>,
        simulations: bool,
    },
    AllItems,
    Everything,
}

impl Request {
    fn scope(&self) -> Result<Scope, Error> {
        if let Some(expected) = &self.expected {
            let names: BTreeSet<_> = expected.keys().map(String::as_str).collect();
            if names != COUNTS.iter().map(|(name, _)| *name).collect() {
                return Err(Error::bad_request());
            }
        }
        match self.clear {
            Action::Orders => self.orders(),
            Action::Items => Err(invalid("This clear is not available yet.")),
            Action::AllItems | Action::Everything
                if self.types.is_some() || self.simulations.is_some() =>
            {
                Err(invalid("types and simulations are only for orders."))
            }
            Action::AllItems => Ok(Scope::AllItems),
            Action::Everything => Ok(Scope::Everything),
        }
    }

    fn orders(&self) -> Result<Scope, Error> {
        let types = self
            .types
            .as_ref()
            .ok_or_else(|| invalid("Name the order types."))?;
        if types.is_empty() {
            return Err(Error::bad_request());
        }
        Ok(Scope::Orders {
            types: types.iter().copied().collect(),
            simulations: self.simulations.unwrap_or(false),
        })
    }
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
            Self::AllItems | Self::Everything => true,
        }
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
}

impl Extent {
    async fn read(db: &mut PgConnection, scope: &Scope) -> Result<Self, Error> {
        let mut stays = totals(db).await?;
        let mut goes = match scope {
            Scope::Orders { types, simulations } => {
                select(db, types).await?;
                order_counts(db, &stays, *simulations).await?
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
        Ok(Self { goes, stays })
    }

    fn answer(&self, done: bool, runs: &[Run]) -> Value {
        json!({"done": done, "goes": self.goes, "stays": self.stays,
               "runs": runs::describe(runs)})
    }
}

async fn totals(db: &mut PgConnection) -> Result<Counts, Error> {
    let counts = COUNTS.map(|(name, rows)| format!("SELECT '{name}', count(*) FROM {rows}"));
    let counts = sqlx::query_as(AssertSqlSafe(counts.join(" UNION ALL ")))
        .fetch_all(db)
        .await?;
    Ok(counts.into_iter().collect())
}

/// Fills the temporary tables with everything that goes. They end with the transaction.
async fn select(db: &mut PgConnection, types: &BTreeSet<Type>) -> sqlx::Result<()> {
    sqlx::raw_sql(
        "CREATE TEMP TABLE clear_order (type text, id uuid, PRIMARY KEY (type, id)) ON COMMIT DROP",
    )
    .execute(&mut *db)
    .await?;
    for order_type in types {
        sqlx::raw_sql(order_type.select_all())
            .execute(&mut *db)
            .await?;
    }
    sqlx::raw_sql(include_str!("clear/select.sql"))
        .execute(db)
        .await?;
    Ok(())
}

/// Counts the selected orders and the plans, which always go.
async fn order_counts(
    db: &mut PgConnection,
    totals: &Counts,
    simulations: bool,
) -> sqlx::Result<Counts> {
    // The name of a temporary table means another table in the next request.
    let selected: Vec<(String, i64)> = sqlx::query_as(include_str!("clear/count.sql"))
        .persistent(false)
        .fetch_all(db)
        .await?;
    let mut goes: Counts = totals.keys().map(|name| (name.clone(), 0)).collect();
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
    let scope = request.scope()?;
    let answer = if request.confirm {
        // A client that disconnects must not stop it between its steps.
        action(async move { clear(&pool, &scope, request.stop_runs, request.expected).await })
            .await?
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
    stop_runs: bool,
    expected: Option<Counts>,
) -> Result<Value, Error> {
    // This part holds no lock, so a refusal is fast and blocks nobody.
    runs::end_lost(pool).await?;
    let mut runs = runs::in_progress(&mut *pool.acquire().await?, scope.stops()).await?;
    if !stop_runs {
        refuse(&runs, scope)?;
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
    if !stop_runs {
        refuse(&started, scope)?;
    }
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
    delete(&mut tx, scope).await?;
    tx.commit().await?;
    if matches!(scope, Scope::Orders { .. }) {
        // The deleted rows are still in the statistics of the next query.
        if let Err(error) = sqlx::query(AssertSqlSafe(tables::analyze_orders()))
            .execute(pool)
            .await
        {
            eprintln!("ANALYZE failed after a clear: {error}");
        }
    }
    Ok(extent.answer(true, &runs))
}

/// Refuses a clear while runs are in progress.
fn refuse(runs: &[Run], scope: &Scope) -> Result<(), Error> {
    let message = match runs {
        [] => return Ok(()),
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
    import::lock(db).await?;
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
        Scope::AllItems | Scope::Everything => {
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
        } => tables::WITH_SIMULATIONS,
        Scope::AllItems => tables::WITH_ITEMS,
        Scope::Everything => tables::EVERYTHING,
    };
    sqlx::query(AssertSqlSafe(tables::truncate(groups)))
        .execute(&mut *db)
        .await?;
    // The control rows name the tables of these headers, so TRUNCATE is not possible here.
    for sql in ["DELETE FROM sched_run", "DELETE FROM mrp_run"] {
        sqlx::query(sql).execute(&mut *db).await?;
    }
    let rest = match scope {
        Scope::Orders { .. } => include_str!("clear/delete.sql"),
        Scope::AllItems => return Ok(()),
        Scope::Everything => include_str!("clear/reset.sql"),
    };
    sqlx::raw_sql(rest).execute(db).await?;
    Ok(())
}
