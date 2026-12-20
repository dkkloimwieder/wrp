//! Admission options for scheduling runs.

use crate::ExtractOptions;

/// Whether the run competes for publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    /// A finite schedule eligible for publication.
    Authoritative,
    /// An independent run that cannot publish.
    Simulation,
}

/// Caller-supplied inputs for one scheduling run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Snapshot parameters and scheduling policy.
    pub extract: ExtractOptions,
    /// Admission and publication policy.
    pub kind: RunKind,
}
