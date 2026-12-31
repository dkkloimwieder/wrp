//! Data in the database that prevents a simulation.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::PgConnection;

use sim_core::settings::{OrdersFrom, RunSettings, StockFrom};

use crate::Error;

/// Names or sentences in one message.
pub(crate) const SHOWN: usize = 10;

/// Data in the database that a simulation cannot start with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DataProblem {
    /// What the database contains.
    pub code: DataProblemCode,
    /// Number of rows.
    pub count: u64,
    /// A text of one line for the planner.
    pub message: String,
}

/// Data that a simulation does not support or does not find.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataProblemCode {
    /// Open work orders.
    OpenWorkOrders,
    /// Firm planned orders that are not converted.
    FirmPlannedOrders,
    /// Open lines of transfer orders.
    OpenTransferOrders,
    /// Active reservations.
    Reservations,
    /// Usable stock with an expiration date.
    ExpiringStock,
    /// Production executions without an end.
    RunningExecutions,
    /// Setup times that depend on the previous job.
    SetupMatrix,
    /// Open purchases without a receipt date.
    UndatedPurchases,
    /// Items that MRP plans, but without a valid source for one of the plans.
    MissingSource,
    /// Make sources without exactly one BOM revision for the whole range.
    BomRevision,
    /// Work centers without an active station that opens.
    ClosedWorkCenters,
    /// Prices, rates and other values without which a cost is unknown.
    Cost,
    /// Items in stock or on order that have no source and so no standard cost.
    StockWithoutCost,
}

/// The rows that [counted] looks for, with the text for one and for several rows.
const COUNTED: [(DataProblemCode, &str, &str); 7] = [
    (
        DataProblemCode::OpenWorkOrders,
        "open work order",
        "open work orders",
    ),
    (
        DataProblemCode::FirmPlannedOrders,
        "firm planned order that is not converted",
        "firm planned orders that are not converted",
    ),
    (
        DataProblemCode::OpenTransferOrders,
        "open transfer order line",
        "open transfer order lines",
    ),
    (
        DataProblemCode::Reservations,
        "active reservation",
        "active reservations",
    ),
    (
        DataProblemCode::ExpiringStock,
        "inventory row with an expiration date",
        "inventory rows with an expiration date",
    ),
    (
        DataProblemCode::RunningExecutions,
        "running production execution",
        "running production executions",
    ),
    (
        DataProblemCode::SetupMatrix,
        "row in the setup matrix",
        "rows in the setup matrix",
    ),
];

impl DataProblemCode {
    /// Returns the codes that [start_run](crate::start_run) checks before it stores a run.
    ///
    /// The calculation finds the other ones, because they need the complete data.
    pub fn before_start() -> impl Iterator<Item = Self> {
        [Self::ExpiringStock, Self::SetupMatrix].into_iter()
    }
}

/// Returns the number of the names and a sentence that lists at most [SHOWN] of them.
///
/// The sentence starts with the matching text for one or for several names.
pub(crate) fn named(
    names: impl IntoIterator<Item = String>,
    (one, several): (&str, &str),
) -> Option<(usize, String)> {
    let names: BTreeSet<_> = names.into_iter().collect();
    let count = names.len();
    if count == 0 {
        return None;
    }
    let text = if count == 1 { one } else { several };
    let shown: Vec<_> = names.into_iter().take(SHOWN).collect();
    let mut message = format!("{count} {text}: {}", shown.join(", "));
    if count > SHOWN {
        message += &format!(" and {} more", count - SHOWN);
    }
    Some((count, message + "."))
}

impl DataProblem {
    // The API shows only the first line of a failed run, so a name must not break the line.
    fn new(code: DataProblemCode, count: usize, message: &str) -> Self {
        Self {
            code,
            count: u64::try_from(count).unwrap_or(u64::MAX),
            message: message.lines().collect::<Vec<_>>().join(" "),
        }
    }

    /// Lists names after the matching text for one or for several of them.
    ///
    /// Returns nothing without a name.
    pub(crate) fn named(
        code: DataProblemCode,
        names: impl IntoIterator<Item = String>,
        texts: (&str, &str),
    ) -> Option<Self> {
        let (count, message) = named(names, texts)?;
        Some(Self::new(code, count, &message))
    }

    /// Joins the first sentences of `count` problems, one for each problem.
    ///
    /// Returns nothing without a problem. Give at most [SHOWN] sentences.
    pub(crate) fn sentences(
        code: DataProblemCode,
        count: usize,
        sentences: &[String],
    ) -> Option<Self> {
        let mut message = sentences.join(" ");
        if count > sentences.len() {
            let more = count - sentences.len();
            message += &format!(" Not shown: {more} more of these problems.");
        }
        (count > 0).then(|| Self::new(code, count, &message))
    }
}

/// Whether a run with these choices uses the rows of a code.
///
/// The setup matrix belongs to the catalog, so it always counts.
fn is_used(code: DataProblemCode, run: &RunSettings) -> bool {
    match code {
        DataProblemCode::SetupMatrix => true,
        DataProblemCode::ExpiringStock => {
            matches!(
                run.effective_stock_from(),
                StockFrom::Live | StockFrom::DataSet
            )
        }
        // The simulation starts with these orders. The ones that cannot start have names.
        _ => false,
    }
}

/// Counts the rows that no simulation can start with on this date.
///
/// This is the only check of these rows. The start of a run calls it before the
/// answer, and the calculation calls it again for the data that it reads.
/// Expired stock and expired reservations do not count, as in MRP. Rows that the choices of
/// the run leave out do not count either.
pub(crate) async fn counted(
    db: &mut PgConnection,
    run: &RunSettings,
    timezone: &str,
) -> Result<Vec<DataProblem>, Error> {
    let mut problems = Vec::new();
    let rows = rows(db, run.start_date, timezone).await?;
    for ((code, one, several), count) in COUNTED.into_iter().zip(rows) {
        if count > 0 && is_used(code, run) {
            let name = if count == 1 { one } else { several };
            let message = format!(
                "The database has {count} {name}. A simulation cannot start with this data."
            );
            problems.push(DataProblem {
                code,
                count,
                message,
            });
        }
    }
    Ok(problems)
}

/// Names the numbers of the rows that the choices of a run leave out.
///
/// Returns nothing if the run uses all rows of the database.
pub(crate) async fn left_out(
    db: &mut PgConnection,
    run: &RunSettings,
) -> Result<Option<String>, Error> {
    let orders = run.orders_from != OrdersFrom::Live;
    let stock = run.effective_stock_from() != StockFrom::Live;
    if !orders && !stock {
        return Ok(None);
    }
    let timezone: String =
        sqlx::query_scalar("SELECT timezone FROM system_setting WHERE singleton_key")
            .fetch_one(&mut *db)
            .await?;
    let known = rows(db, run.start_date, &timezone).await?;
    let known = |code| {
        let place = COUNTED.iter().position(|(counted, ..)| *counted == code);
        place
            .and_then(|place| known.get(place))
            .copied()
            .unwrap_or(0)
    };
    let own: Vec<i64> = sqlx::query_scalar(
        "SELECT ARRAY[
             (SELECT count(*) FROM sales_order_line l
              JOIN sales_order h ON h.id = l.sales_order_id
              JOIN sales_order_status hs ON hs.id = h.status_id
              JOIN sales_order_line_status ls ON ls.id = l.status_id
              WHERE hs.open AND ls.open
                AND coalesce(l.ordered_quantity > l.fulfilled_quantity, true)),
             (SELECT count(*) FROM demand_forecast WHERE quantity > 0),
             (SELECT count(*) FROM purchase_order_line l
              JOIN purchase_order h ON h.id = l.purchase_order_id
              JOIN purchase_order_status hs ON hs.id = h.status_id
              JOIN purchase_order_line_status ls ON ls.id = l.status_id
              WHERE hs.open AND ls.open
                AND coalesce(l.ordered_quantity > l.received_quantity, true)),
             (SELECT count(*) FROM inventory i
              JOIN inventory_status s ON s.id = i.status_id
              JOIN location l ON l.id = i.location_id
              JOIN location_type t ON t.id = l.type_id
              WHERE NOT i.composite AND i.quantity > 0 AND s.active AND t.nettable)
         ]",
    )
    .fetch_one(db)
    .await?;
    let own = |place: usize| own.get(place).map_or(0, |n| u64::try_from(*n).unwrap_or(0));
    let rows = [
        (orders, own(0), "open sales line", "open sales lines"),
        (orders, own(1), "forecast row", "forecast rows"),
        (orders, own(2), "open purchase line", "open purchase lines"),
        (
            orders,
            known(DataProblemCode::OpenWorkOrders),
            "open work order",
            "open work orders",
        ),
        (
            orders,
            known(DataProblemCode::FirmPlannedOrders),
            "firm planned order",
            "firm planned orders",
        ),
        (
            orders,
            known(DataProblemCode::OpenTransferOrders),
            "open transfer order line",
            "open transfer order lines",
        ),
        (
            orders,
            known(DataProblemCode::Reservations),
            "active reservation",
            "active reservations",
        ),
        (stock, own(3), "row of stock", "rows of stock"),
    ];
    let rows = rows
        .into_iter()
        .filter(|(left, count, ..)| *left && *count > 0);
    let names: Vec<_> = rows
        .map(|(_, count, one, several)| {
            format!("{count} {}", if count == 1 { one } else { several })
        })
        .collect();
    Ok((!names.is_empty()).then(|| {
        format!(
            "The run leaves out these rows of the database: {}.",
            names.join(", ")
        )
    }))
}

/// Tells how a run treats firm planned orders and reservations.
pub(crate) async fn freed(
    db: &mut PgConnection,
    run: &RunSettings,
    timezone: &str,
) -> Result<Option<String>, Error> {
    if run.orders_from == OrdersFrom::Generated {
        return Ok(None);
    }
    let rows = rows(db, run.start_date, timezone).await?;
    let count = |code| {
        let place = COUNTED.iter().position(|(known, ..)| *known == code);
        place
            .and_then(|place| rows.get(place))
            .copied()
            .unwrap_or(0)
    };
    let mut texts = Vec::new();
    match count(DataProblemCode::FirmPlannedOrders) {
        0 => {}
        1 => texts.push("starts 1 firm planned order as a released order".to_owned()),
        n => texts.push(format!("starts {n} firm planned orders as released orders")),
    }
    match count(DataProblemCode::Reservations) {
        0 => {}
        1 => texts.push("does not keep 1 reservation".to_owned()),
        n => texts.push(format!("does not keep {n} reservations")),
    }
    Ok((!texts.is_empty()).then(|| format!("The simulation {}.", texts.join(" and "))))
}

/// Counts the rows of each entry of [COUNTED].
async fn rows(
    db: &mut PgConnection,
    start_date: NaiveDate,
    timezone: &str,
) -> Result<Vec<u64>, Error> {
    let start_at: DateTime<Utc> =
        sqlx::query_scalar(concat!("SELECT ", wamn_mrp::day_start_sql!("$1", "$2")))
            .bind(start_date)
            .bind(timezone)
            .fetch_one(&mut *db)
            .await?;
    // In the order of COUNTED.
    let rows: Vec<i64> = sqlx::query_scalar(concat!(
        "WITH reservation AS (",
        include_str!("../../wamn-mrp/src/extract/active_allocation_lines.sql"),
        ") SELECT ARRAY[
             (SELECT count(*) FROM work_order w JOIN work_order_status s ON s.id = w.status_id
              WHERE s.open),
             (SELECT count(*) FROM mrp_firm_planned_order WHERE status = 'firmed'),
             (SELECT count(*) FROM transfer_order_line l
              JOIN transfer_order h ON h.id = l.transfer_order_id
              JOIN transfer_order_status hs ON hs.id = h.status_id
              JOIN transfer_order_line_status ls ON ls.id = l.status_id
              WHERE hs.open AND ls.open
                AND (l.fulfilled_quantity > l.received_quantity OR l.quantity > l.fulfilled_quantity)),
             (SELECT count(*) FROM reservation),
             (SELECT count(*) FROM inventory i
              JOIN inventory_status s ON s.id = i.status_id
              JOIN location l ON l.id = i.location_id
              JOIN location_type t ON t.id = l.type_id
              JOIN lot ON lot.id = i.lot_id
              JOIN lot_status ls ON ls.id = lot.status_id
              WHERE NOT i.composite AND i.quantity > 0 AND s.active AND t.nettable AND ls.active
                AND isfinite(lot.expiration_at)
                AND (lot.expiration_at AT TIME ZONE $2)::date > $3),
             (SELECT count(*) FROM production_execution
              WHERE started_at IS NOT NULL AND ended_at IS NULL),
             (SELECT count(*) FROM sched_setup_matrix)
         ]",
    ))
    .bind(start_at)
    .bind(timezone)
    .bind(start_date)
    .fetch_one(db)
    .await?;
    let rows = rows.into_iter().map(|count| {
        let count = u64::try_from(count).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        Ok(count)
    });
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::{DataProblem, DataProblemCode};

    #[test]
    fn a_message_is_one_line_and_names_at_most_ten_records() -> Result<(), &'static str> {
        let code = DataProblemCode::StockWithoutCost;
        let texts = ("item is odd", "items are odd");
        let list = |count: usize| (1..=count).map(|n| format!("i{n:02}")).collect::<Vec<_>>();
        assert_eq!(DataProblem::named(code, list(0), texts), None);
        let one = DataProblem::named(code, ["a\nb".to_owned()], texts).ok_or("one")?;
        assert_eq!((one.count, &*one.message), (1, "1 item is odd: a b."));
        let ten = DataProblem::named(code, list(10), texts).ok_or("ten")?;
        assert!(ten.message.ends_with("i09, i10."), "{}", ten.message);
        let twelve = DataProblem::named(code, list(12), texts).ok_or("twelve")?;
        assert_eq!(twelve.count, 12);
        assert!(twelve.message.starts_with("12 items are odd: i01, "));
        assert!(twelve.message.ends_with("i10 and 2 more."));
        Ok(())
    }

    #[test]
    fn sentences_are_joined_and_the_rest_is_counted() -> Result<(), &'static str> {
        let code = DataProblemCode::Cost;
        let two = ["S1.".to_owned(), "S2.".to_owned()];
        assert_eq!(DataProblem::sentences(code, 0, &[]), None);
        let all = DataProblem::sentences(code, 2, &two).ok_or("all")?;
        assert_eq!((all.count, &*all.message), (2, "S1. S2."));
        let more = DataProblem::sentences(code, 13, &two).ok_or("more")?;
        assert_eq!(more.count, 13);
        assert_eq!(
            more.message,
            "S1. S2. Not shown: 11 more of these problems."
        );
        Ok(())
    }
}
