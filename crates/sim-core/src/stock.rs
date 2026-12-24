//! Quantities for each item, site and demand pool.
//!
//! Usable units are reserved or free. Goods in processing are not usable
//! yet, so the balance counts them separately. Each balance also counts
//! what went in and out, which is the check of every movement.

use std::collections::BTreeMap;
use std::sync::Arc;

use mrp_core::{PoolNodeKey, qty};
use rust_decimal::Decimal;

use crate::{SimError, error};

/// Adds two quantities or values without loss.
pub(crate) fn add(a: Decimal, b: Decimal) -> Result<Decimal, SimError> {
    qty::checked_add(a, b).map_err(|_| error::arithmetic_overflow("quantity or value"))
}

/// Subtracts two quantities or values without loss.
pub(crate) fn subtract(a: Decimal, b: Decimal) -> Result<Decimal, SimError> {
    qty::checked_sub(a, b).map_err(|_| error::arithmetic_overflow("quantity or value"))
}

/// Multiplies two quantities. Digits after the 28th are rounded.
pub(crate) fn multiply(a: Decimal, b: Decimal) -> Result<Decimal, SimError> {
    a.checked_mul(b)
        .ok_or_else(|| error::arithmetic_overflow("quantity or value"))
}

/// Where received goods come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Receipt {
    /// Goods from a vendor.
    Purchase,
    /// Good units of a job.
    Job,
    /// Goods from another site.
    Transfer,
}

/// Why units leave the stock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Issue {
    /// A job takes its parts.
    Use,
    /// A sale ships.
    Ship,
    /// A transfer leaves for another site.
    Send,
}

/// Units that went in and out since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flows {
    /// Usable units at the start.
    pub opening: Decimal,
    /// Units received from vendors.
    pub purchased: Decimal,
    /// Good units received from jobs.
    pub made: Decimal,
    /// Units received from other sites.
    pub transferred_in: Decimal,
    /// Received units that became usable.
    pub released: Decimal,
    /// Units that jobs took.
    pub used: Decimal,
    /// Units that sales shipped.
    pub shipped: Decimal,
    /// Units sent to other sites.
    pub sent: Decimal,
}

/// Units of one item in one demand pool at one site.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Balance {
    usable: Decimal,
    reserved: Decimal,
    processing: Decimal,
    flows: Flows,
}

impl Balance {
    /// Returns the units that can be taken, reserved units included.
    pub fn usable(&self) -> Decimal {
        self.usable
    }

    /// Returns the usable units that belong to a need.
    pub fn reserved(&self) -> Decimal {
        self.reserved
    }

    /// Returns the usable units that belong to nobody.
    pub fn free(&self) -> Decimal {
        // Both have the scale of their quantities, and the first is never smaller.
        self.usable - self.reserved
    }

    /// Returns the received units that are not usable yet.
    pub fn processing(&self) -> Decimal {
        self.processing
    }

    /// Returns what went in and out since the start.
    pub fn flows(&self) -> &Flows {
        &self.flows
    }
}

/// The stock of every item, site and demand pool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stock {
    balances: BTreeMap<Arc<PoolNodeKey>, Balance>,
}

impl Stock {
    /// Returns one balance, which is zero for a node without any movement.
    pub fn balance(&self, node: &PoolNodeKey) -> Balance {
        self.balances.get(node).copied().unwrap_or_default()
    }

    /// Iterates over the balances by item, site and pool.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&PoolNodeKey, &Balance)> {
        self.balances.iter().map(|(node, b)| (&**node, b))
    }

    fn entry(&mut self, node: &Arc<PoolNodeKey>) -> &mut Balance {
        self.balances.entry(node.clone()).or_default()
    }

    /// Adds units that are usable at the start.
    pub(crate) fn open(
        &mut self,
        node: &Arc<PoolNodeKey>,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let row = self.entry(node);
        row.usable = add(row.usable, quantity)?;
        row.flows.opening = add(row.flows.opening, quantity)?;
        Ok(())
    }

    /// Puts received units into processing.
    pub(crate) fn receive(
        &mut self,
        node: &Arc<PoolNodeKey>,
        receipt: Receipt,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let row = self.entry(node);
        row.processing = add(row.processing, quantity)?;
        let flow = match receipt {
            Receipt::Purchase => &mut row.flows.purchased,
            Receipt::Job => &mut row.flows.made,
            Receipt::Transfer => &mut row.flows.transferred_in,
        };
        *flow = add(*flow, quantity)?;
        Ok(())
    }

    /// Makes units in processing usable. They stay free until somebody reserves them.
    pub(crate) fn release(
        &mut self,
        node: &Arc<PoolNodeKey>,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let row = self.entry(node);
        assert!(
            quantity <= row.processing,
            "only {} units of {node:?} are in processing, not {quantity}",
            row.processing
        );
        row.processing = subtract(row.processing, quantity)?;
        row.usable = add(row.usable, quantity)?;
        row.flows.released = add(row.flows.released, quantity)?;
        Ok(())
    }

    /// Reserves free units.
    pub(crate) fn reserve(
        &mut self,
        node: &Arc<PoolNodeKey>,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let row = self.entry(node);
        assert!(
            quantity <= row.free(),
            "only {} units of {node:?} are free, not {quantity}",
            row.free()
        );
        row.reserved = add(row.reserved, quantity)?;
        Ok(())
    }

    /// Makes reserved units free.
    pub(crate) fn unreserve(
        &mut self,
        node: &Arc<PoolNodeKey>,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let row = self.entry(node);
        assert!(
            quantity <= row.reserved,
            "only {} units of {node:?} are reserved, not {quantity}",
            row.reserved
        );
        row.reserved = subtract(row.reserved, quantity)?;
        Ok(())
    }

    /// Makes every unit free.
    pub(crate) fn unreserve_all(&mut self) {
        for row in self.balances.values_mut() {
            row.reserved = Decimal::ZERO;
        }
    }

    /// Takes free units out of the stock.
    pub(crate) fn issue(
        &mut self,
        node: &Arc<PoolNodeKey>,
        issue: Issue,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let row = self.entry(node);
        assert!(
            quantity <= row.free(),
            "only {} units of {node:?} are free, not {quantity}",
            row.free()
        );
        row.usable = subtract(row.usable, quantity)?;
        let flow = match issue {
            Issue::Use => &mut row.flows.used,
            Issue::Ship => &mut row.flows.shipped,
            Issue::Send => &mut row.flows.sent,
        };
        *flow = add(*flow, quantity)?;
        Ok(())
    }

    /// Checks that no balance is negative and that every unit is explained.
    ///
    /// # Panics
    ///
    /// Panics at the first balance that is wrong, because it shows a program error.
    pub(crate) fn check(&self) {
        for (node, row) in &self.balances {
            let Balance {
                usable,
                reserved,
                processing,
                flows,
            } = row;
            assert!(
                Decimal::ZERO <= *reserved && reserved <= usable && Decimal::ZERO <= *processing,
                "the balance of {node:?} is impossible: {row:?}"
            );
            assert_eq!(
                flows.opening + flows.released - flows.used - flows.shipped - flows.sent,
                *usable,
                "the usable stock of {node:?} does not match its movements"
            );
            assert_eq!(
                flows.purchased + flows.made + flows.transferred_in - flows.released,
                *processing,
                "the goods in processing of {node:?} do not match their movements"
            );
        }
    }
}
