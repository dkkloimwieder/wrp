//! Outcomes of successful scheduling runs.

use uuid::Uuid;

use crate::PersistSummary;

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
