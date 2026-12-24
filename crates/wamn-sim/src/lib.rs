//! Reads the start data of a simulation and stores its results.

#![warn(missing_docs)]

mod change;
mod charts;
mod control;
mod engine;
mod error;
mod launch;
mod manage;
mod message;
pub mod metric;
mod problems;
mod run;
mod settings;
mod start;
mod store;
mod table;
mod unbuilt;
mod vary;

pub use control::{Counters, NewRun, RunHandle, admit, fail_lost_runs};
pub use error::Error;
pub use launch::{StartedRun, start_run};
pub use manage::{MAX_DELETED_RUNS, cancel_run, delete_runs};
pub use problems::{DataProblem, DataProblemCode};
pub use run::{Progress, execute};
pub use settings::{
    CompleteSettings, SimulationSettings, complete_settings, parse_settings, processors,
};
#[doc(inline)]
pub use sim_core::settings::SettingFault;
pub use start::start_data;
pub use store::{
    ListOptions, RunList, RunRecord, RunSort, RunStatus, StoredRun, list_runs, read_record,
    read_run,
};
pub use table::format_run;
pub use vary::Vary;

/// A run with a short time between two progress updates, for integration tests.
#[cfg(feature = "test-util")]
pub mod test_util {
    pub use crate::run::execute_every;
}
