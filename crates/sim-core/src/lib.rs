//! Pure simulation of the factory under planning policies, without a database.

#![warn(missing_docs)]

pub mod assign;
pub mod basis;
pub mod calendar;
pub mod causes;
pub mod charts;
pub mod conditions;
pub mod demand;
pub mod engine;
mod error;
#[cfg(feature = "test-util")]
pub mod fixture;
pub mod ids;
pub mod input;
pub mod item_check;
pub mod item_settings;
pub mod late_days;
pub mod ledger;
pub mod matrix;
pub mod open_orders;
mod pegs;
mod plan_input;
pub mod planner;
pub mod proposals;
mod quantile;
pub mod recording;
pub mod registry;
pub mod runner;
mod sched_input;
pub mod settings;
mod shop;
pub mod stations;
mod stats;
pub mod stock;
pub mod vendors;
pub mod waits;
pub mod warm_up;
pub mod world;

pub mod events;
pub mod extra_hours;
pub mod problems;
pub mod random;
pub mod release;
pub mod report;
pub mod result;

#[doc(inline)]
pub use error::SimError;
