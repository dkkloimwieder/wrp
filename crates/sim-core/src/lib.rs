//! Pure simulation of the factory under planning policies, without a database.

#![warn(missing_docs)]

pub mod assign;
pub mod basis;
pub mod calendar;
pub mod causes;
pub mod engine;
mod error;
#[cfg(feature = "test-util")]
pub mod fixture;
pub mod ids;
mod input;
pub mod ledger;
mod pegs;
mod plan_input;
mod runner;
mod sched_input;
pub mod settings;
pub mod stations;
mod stats;
pub mod stock;
pub mod world;

pub mod events;
pub mod random;
pub mod report;
pub mod result;

#[doc(inline)]
pub use error::SimError;
