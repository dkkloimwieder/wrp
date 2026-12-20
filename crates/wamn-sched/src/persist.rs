//! Row counts for scheduling results.

/// Rows written in one committed persistence transaction.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PersistSummary {
    /// Operation schedules.
    pub operations: u64,
    /// Resource booking segments.
    pub bookings: u64,
    /// Capacity load rows.
    pub load_rows: u64,
    /// Scheduling exceptions.
    pub exceptions: u64,
    /// Captured work order inputs.
    pub work_orders: u64,
}
