//! Operation facts shared by the database readers.

use chrono::NaiveDate;
use mrp_core::open_job::{Facts, Posting, Step, Work};
use rust_decimal::Decimal;
use sqlx::{FromRow, PgConnection, Row as _};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Row {
    order_number: String,
    job: Uuid,
    id: Uuid,
    started: Decimal,
    promised: Decimal,
    built: Decimal,
    rate: Decimal,
    whole: bool,
    yield_pct: Decimal,
    scrap: Decimal,
    finished: bool,
    target: Option<Decimal>,
    completed: Decimal,
    bad: Vec<String>,
}

/// Stored facts of an order, keyed by operation in route order.
pub struct Order {
    /// Operation IDs.
    pub ids: Vec<Uuid>,
    /// Inputs to the forecast.
    pub facts: Facts,
    /// Forecast of work and receipts.
    pub work: Work,
}

/// Open jobs and their operations.
#[derive(Default)]
pub struct Progress {
    order: Option<Uuid>,
    /// Orders with operations.
    pub jobs: BTreeMap<Uuid, Order>,
    /// Work and incompatible execution units.
    pub steps: BTreeMap<Uuid, (Step, Vec<String>)>,
}

impl Progress {
    /// Read all open jobs from the transaction snapshot.
    ///
    /// # Errors
    ///
    /// Returns database or quantity errors.
    pub async fn read(db: &mut PgConnection) -> Result<Self, crate::Error> {
        Self::read_with(db, |_, e| e.into(), crate::error::work_order_fault).await
    }

    /// Let the scheduler identify the operation with an invalid quantity.
    ///
    /// # Errors
    ///
    /// Returns database or operation errors.
    pub async fn read_with<E: From<sqlx::Error>>(
        db: &mut PgConnection,
        invalid: impl Fn(&str, sqlx::Error) -> E,
        fault: impl Fn(&str, String) -> E,
    ) -> Result<Self, E> {
        Self::read_jobs(db, None, invalid, fault).await
    }

    /// Read a single order after locking its operations and lines.
    ///
    /// # Errors
    ///
    /// Returns database or quantity errors.
    pub async fn read_order(db: &mut PgConnection, id: Uuid) -> Result<Self, crate::Error> {
        Self::read_jobs(
            db,
            Some(id),
            |_, e| e.into(),
            crate::error::work_order_fault,
        )
        .await
    }

    async fn read_jobs<E: From<sqlx::Error>>(
        db: &mut PgConnection,
        order: Option<Uuid>,
        invalid: impl Fn(&str, sqlx::Error) -> E,
        fault: impl Fn(&str, String) -> E,
    ) -> Result<Self, E> {
        let raw = sqlx::query(include_str!("extract/operation_progress.sql"))
            .bind(order)
            .fetch_all(db)
            .await?;
        let mut rows = Vec::with_capacity(raw.len());
        for row in raw {
            let name: &str = row.try_get("name")?;
            rows.push(Row::from_row(&row).map_err(|e| invalid(name, e))?);
        }
        let mut out = Self {
            order,
            ..Self::default()
        };
        for group in rows.chunk_by(|a, b| a.job == b.job) {
            let r = &group[0];
            let facts = Facts {
                started: r.started,
                promised: r.promised,
                built: r.built,
                rate: r.rate,
                whole: r.whole,
                steps: group
                    .iter()
                    .map(|s| Posting {
                        yield_pct: s.yield_pct,
                        completed: s.completed,
                        scrap: s.scrap,
                        finished: s.finished,
                        target: s.target,
                    })
                    .collect(),
            };
            let work = facts
                .forecast()
                .map_err(|e| fault(&r.order_number, e.to_string()))?;
            for (row, step) in group.iter().zip(&work.steps) {
                out.steps.insert(row.id, (*step, row.bad.clone()));
            }
            out.jobs.insert(
                r.job,
                Order {
                    ids: group.iter().map(|r| r.id).collect(),
                    facts,
                    work,
                },
            );
        }
        Ok(out)
    }
    pub(crate) fn columns(&self) -> (Vec<Uuid>, Vec<Decimal>, Vec<Decimal>, Vec<bool>) {
        let mut cols = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (&id, (s, bad)) in &self.steps {
            cols.0.push(id);
            cols.1.push(s.input);
            cols.2.push(s.open);
            cols.3.push(!bad.is_empty());
        }
        cols
    }
}

/// A stored input and its balance in base units.
pub struct Input {
    /// Original line and scheduling fields.
    pub row: sqlx::postgres::PgRow,
    /// Component facts when the conversion is valid.
    pub part: Option<mrp_core::open_job::Part>,
    /// Remaining need before checking line status.
    pub quantity: Option<Decimal>,
    /// Include in planning, also when validation must report a fault.
    pub open: bool,
}

impl Progress {
    /// Read input lines in route order from the same snapshot.
    ///
    /// # Errors
    ///
    /// Returns database or quantity errors.
    pub async fn parts(
        &self,
        db: &mut PgConnection,
        timezone: &str,
        date: NaiveDate,
    ) -> sqlx::Result<Vec<Input>> {
        sqlx::query(include_str!("extract/open_inputs.sql"))
            .bind(timezone)
            .bind(date)
            .bind(self.order)
            .fetch_all(db)
            .await?
            .into_iter()
            .map(|row| self.input(row))
            .collect()
    }

    fn input(&self, row: sqlx::postgres::PgRow) -> sqlx::Result<Input> {
        let job = &self
            .jobs
            .get(&row.try_get::<Uuid, _>("work_order_id")?)
            .ok_or(sqlx::Error::RowNotFound)?
            .facts;
        let start = job.started;
        let input = self
            .steps
            .get(&row.try_get::<Uuid, _>("operation_id")?)
            .ok_or(sqlx::Error::RowNotFound)?
            .0
            .material_input;
        let expected = row.try_get::<Option<Decimal>, _>("expected_quantity")?;
        let used: Decimal = row.try_get("consumed_quantity")?;
        let pct: Decimal = row.try_get("component_yield_pct")?;
        let mut outstanding = expected.is_some_and(|n| n * Decimal::ONE_HUNDRED > used * pct);
        let part = if let Some(rate) = row.try_get::<Option<Decimal>, _>("conversion_rate")? {
            let ratio = row
                .try_get::<Option<Decimal>, _>("numerator")?
                .zip(row.try_get::<Option<Decimal>, _>("denominator")?)
                .map(|(n, d)| (n * rate, d * job.rate));
            let p = mrp_core::open_job::Part {
                expected: expected.unwrap_or_default() * rate,
                used: used * rate,
                ratio,
                per_unit: row
                    .try_get::<Option<Decimal>, _>("quantity_per_unit")?
                    .map(|n| (n * rate, job.rate)),
                line_rate: rate,
                pct,
                whole: row.try_get("whole_units")?,
            };
            if let Some((n, d)) = ratio.filter(|&r| p.factors(start) == r) {
                outstanding = start * n * Decimal::ONE_HUNDRED > p.used * d * pct;
            }
            Some(p)
        } else {
            None
        };
        let quantity = part
            .filter(|_| expected.is_some())
            .map(|p| p.balance(start, input));
        // Keep invalid conversions and inputs too small even before losses.
        let open = row.try_get::<bool, _>("active")?
            && (row.try_get::<Option<&str>, _>("ratio_line")?.is_some()
                || (outstanding
                    && row.try_get::<Option<Uuid>, _>("item_id")?.is_some()
                    && (quantity != Some(Decimal::ZERO)
                        || part.is_some_and(|p| p.gross(start, start).is_zero()))));
        Ok(Input {
            row,
            part,
            quantity,
            open,
        })
    }
}
