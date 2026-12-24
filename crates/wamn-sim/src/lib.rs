//! Reads the start data of a simulation and stores its results.

#![warn(missing_docs)]

mod control;
mod error;
mod run;
mod simulation;
mod start;
mod store;
mod table;

pub use control::{Counters, NewRun, RunHandle, admit, fail_lost_runs};
pub use error::{Error, StartFault};
pub use run::{Progress, execute};
#[doc(inline)]
pub use sim_core::settings::SettingFault;
pub use simulation::{SimulatedRun, Simulation, simulate};
pub use start::start_data;
pub use store::{ListOptions, RunList, RunRecord, RunStatus, StoredRun, list_runs, read_run};
pub use table::format_run;

/// A run with a short time between two progress updates, for integration tests.
#[cfg(feature = "test-util")]
pub mod test_util {
    pub use crate::run::execute_every;
}
