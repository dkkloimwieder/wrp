//! Operation facts shared by the database readers.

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
        let raw = sqlx::query(include_str!("extract/operation_progress.sql"))
            .fetch_all(db)
            .await?;
        let mut rows = Vec::with_capacity(raw.len());
        for row in raw {
            let name: &str = row.try_get("name")?;
            rows.push(Row::from_row(&row).map_err(|e| invalid(name, e))?);
        }
        let mut out = Self::default();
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
