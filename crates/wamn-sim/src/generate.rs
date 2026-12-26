//! Generated start data: sales orders and opening stock that exist only in one run.
//!
//! Each kind of data has its own module. [catalog] is the only module that reads the
//! database. All others are pure: the same input gives the same rows, and the order of the
//! input rows does not matter.

pub mod catalog;
pub mod orders;

/// A reason why the catalog cannot give the requested data.
///
/// Each caller writes its own sentence, because the settings have other names there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemandFault {
    /// A site has fewer items for a sale than requested.
    TooFewItems {
        /// Items that qualify.
        available: usize,
        /// The requested number of BOM levels.
        min_levels: u64,
    },
    /// An item has no working day for its orders.
    NoWorkingDay {
        /// Number of the item.
        item: String,
    },
    /// A date is past year 9999.
    LateDate {
        /// The setting that moves the date.
        field: &'static str,
    },
}
