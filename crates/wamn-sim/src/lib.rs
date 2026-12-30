//! Reads the start data of a simulation and stores its results.

#![warn(missing_docs)]

mod cases;
mod change;
mod charts;
mod check;
mod control;
mod data_set;
mod engine;
mod error;
mod estimate;
mod facts;
mod fingerprint;
pub mod generate;
mod given;
mod item_check;
mod launch;
mod manage;
mod message;
pub mod metric;
mod open_orders;
mod problems;
mod record;
mod remaining;
mod run;
mod setting_list;
mod settings;
mod start;
mod start_answer;
mod start_choice;
mod start_read;
mod store;
mod table;
mod test_run;
mod vary;
mod vendors;
mod warm_up;

pub use check::{CheckAnswer, CheckedCase, Estimate, check_settings};
pub use control::{Counters, NewRun, RunHandle, StartFacts, admit, fail_lost_runs};
pub use data_set::{
    DataSet, MAX_DELETED_DATA_SETS, MAX_ROWS, OPERATIONS, RowFault, Summary, UsedDataSet,
    delete_data_sets, list_data_sets, store_data_set,
};
pub use error::Error;
pub use estimate::{Speed, last_speed};
pub use item_check::{ItemCheckRequest, read_center_check, read_item_check};
pub use launch::{StartedRun, start_run};
pub use manage::{MAX_DELETED_RUNS, cancel_run, delete_runs};
pub use problems::{DataProblem, DataProblemCode};
pub use record::StoredCondition;
pub use run::{Progress, execute};
pub use setting_list::setting_list;
pub use settings::{
    CompleteSettings, SimulationSettings, complete_settings, parse_settings, processors,
};
#[doc(inline)]
pub use sim_core::settings::SettingFault;
pub use start::start_data;
pub use start_answer::{
    CheckedCenter, CheckedForecasts, CheckedLoad, CheckedOrders, CheckedStock, DataSetName,
};
pub use store::{
    ListOptions, RunList, RunRecord, RunSort, RunStatus, StoredRun, list_runs, read_record,
    read_run,
};
pub use table::{format_check, format_run};
pub use test_run::{
    TestCase, TestChange, TestPolicy, TestRequest, TestResult, check_test, read_test, start_test,
};
pub use vary::Vary;

/// A run with a short time between two progress updates, for integration tests.
#[cfg(feature = "test-util")]
pub mod test_util {
    pub use crate::facts::with_demand_limit;
    pub use crate::fingerprint::tables as fingerprint_tables;
    pub use crate::run::execute_every;
}
