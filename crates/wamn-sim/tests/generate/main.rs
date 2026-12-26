//! The pure generators of orders and stock, without a database.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod curve;
mod load;
mod orders;
mod profile;
mod shop;
mod stock;
mod target;
