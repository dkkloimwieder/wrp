//! End-to-end scheduling and verification.

use sched_core::explain::{ExplainContext, ExplainLimits, Explanation};
use sched_core::material::Supply;
use sched_core::{
    CapacityMode, SchedError, SchedulingResult, schedule, schedule_explained, verify_schedule,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::control::{self, RunHandle};
use crate::{Error, Extracted, PersistSummary, RunOptions, extract};

/// Status of a successful run at completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// Published as the authoritative schedule.
    Published,
    /// Simulation finished successfully.
    Completed,
}

/// Committed outcome of a scheduling run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// Orders made firm at publication.
    pub firmed_orders: i32,
    /// Ledger entry for the run.
    pub run_id: Uuid,
    /// Status at completion of the run.
    pub status: RunStatus,
    /// Authoritative admission number, or zero for a simulation.
    pub admission_seq: i64,
    /// Recoverable discrepancies reported during extraction.
    pub warnings: Vec<String>,
    /// Rows written to each output table.
    pub counts: PersistSummary,
}

/// Admits, extracts, schedules, verifies and commits one run.
///
/// A finite schedule gets an explanation in its own tables.
///
/// # Errors
///
/// Returns the original error and tries to record it on the admitted run.
pub async fn run(pool: &PgPool, options: &RunOptions) -> Result<RunOutcome, Error> {
    run_with_limits(pool, options, ExplainLimits::default()).await
}

/// Runs like [run] with other limits for the explanation.
///
/// # Errors
///
/// Returns the original error and tries to record it on the admitted run.
pub async fn run_with_limits(
    pool: &PgPool,
    options: &RunOptions,
    limits: ExplainLimits,
) -> Result<RunOutcome, Error> {
    let mut handle = control::admit(pool, options).await?;
    let outcome = async {
        let options = handle.options();
        let extracted = extract::extract_for_run(pool, &options.extract, options.run_type).await?;
        let (result, explanation) = match extracted.snapshot.config.capacity_mode {
            CapacityMode::Infinite => (schedule(&extracted.snapshot)?, None),
            CapacityMode::Finite => {
                let (result, explanation) = explained(&extracted, limits)?;
                (result, Some(explanation))
            }
        };
        verify_schedule(&extracted.snapshot, &result)?;
        control::finish(pool, &mut handle, &extracted, &result, explanation.as_ref()).await
    }
    .await;
    record_failure(pool, &mut handle, outcome).await
}

fn explained(
    extracted: &Extracted,
    limits: ExplainLimits,
) -> Result<(SchedulingResult, Explanation), SchedError> {
    let orders = extracted.ejected_orders.iter().map(|e| {
        let supply = Supply::Order(e.order.order_ref.clone());
        (supply, e.order.durable_key.clone())
    });
    let transfers = extracted.ejected_transfers.iter().map(|e| {
        let supply = Supply::Transfer(e.transfer.transfer_ref.clone());
        (supply, e.transfer.durable_key.clone())
    });
    let sales: Vec<_> = extracted.sales.iter().map(|s| s.sale.clone()).collect();
    let receipts = extracted.receipts.iter();
    schedule_explained(
        &extracted.snapshot,
        &ExplainContext {
            parts: &extracted.parts,
            ejected_supplies: &extracted.ejected_supplies,
            ejected: &orders.chain(transfers).collect(),
            sales: &sales,
            goods_processing: &receipts
                .map(|(id, r)| (id.clone(), r.lag.clone()))
                .collect(),
            receiving_days: &extracted.receiving_days,
            limits,
        },
    )
}

async fn record_failure(
    pool: &PgPool,
    handle: &mut RunHandle,
    outcome: Result<RunOutcome, Error>,
) -> Result<RunOutcome, Error> {
    if let Err(error) = &outcome {
        // A database failure may also prevent recording the original error.
        let _ = control::fail(pool, handle, &error.to_string()).await;
    }
    outcome
}

/// Commits caller-supplied rows for tests of persistence and rollback.
///
/// # Errors
///
/// Returns the original completion error after trying to record it on the run.
#[cfg(feature = "test-util")]
pub async fn complete(
    pool: &PgPool,
    handle: &mut RunHandle,
    extracted: &Extracted,
    result: &SchedulingResult,
) -> Result<RunOutcome, Error> {
    let outcome = control::finish(pool, handle, extracted, result, None).await;
    record_failure(pool, handle, outcome).await
}
