//! Who may take which units.
//!
//! Hard links and fixed plans reserve stock. Soft claims track losses. A
//! need takes the units that are reserved for it and free units, never the
//! units of another need. The next plan replaces every assignment.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::RangeInclusive;
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use mrp_core::{
    CompactPlanningResult, DemandRef, ExtKey, OrderType, PlannedOrderId, PlannedOrderView,
    PoolNodeKey, ReqId, RequirementView,
};
use rust_decimal::Decimal;
use sched_core::{SchedTime, shared::SupplyLinks};

use crate::ids::{NeedKey, PegSupply, SaleId, SupplyKey, TransferId, job_line};
use crate::stock::{Issue, Stock, add, subtract};
use crate::world::BookedOperation;
use crate::world::World;
use crate::{SimError, error};

/// A need of the current plan that is not served yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    node: Arc<PoolNodeKey>,
    rank: ReqId,
    pub(crate) need_date: NaiveDate,
    open: Decimal,
    reserved: Decimal,
    // Credit for loss accounting only. Another need may take these units.
    soft: Decimal,
    suppliers: Vec<SupplyKey>,
}

impl Need {
    /// Returns the item, site and pool of the units.
    pub fn node(&self) -> &PoolNodeKey {
        &self.node
    }

    pub(crate) fn shared_node(&self) -> Arc<PoolNodeKey> {
        self.node.clone()
    }

    pub(crate) fn rank(&self) -> ReqId {
        self.rank
    }

    /// Returns the units that this need still has to take.
    pub fn open(&self) -> Decimal {
        self.open
    }

    /// Returns the units in stock that belong to this need.
    pub fn reserved(&self) -> Decimal {
        self.reserved
    }

    /// Returns the orders that will bring units for this need, in key order.
    pub fn suppliers(&self) -> &[SupplyKey] {
        &self.suppliers
    }
}

/// Units of a coming order that belong to one need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    /// Units reserved on arrival. Soft claims only trace production losses.
    pub binding: Decimal,
    /// Need that gets the units.
    pub need: NeedKey,
    /// Place in the line. MRP orders the needs of a pool by date, priority and key.
    pub rank: ReqId,
    /// Units that the plan gave to the need.
    pub quantity: Decimal,
    /// Date on which MRP expects the units. Absent if nobody knows it.
    pub ready: Option<NaiveDate>,
    /// Whether MRP expects the units after the need date.
    pub late: bool,
}

/// When the parts of an order are complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartsArrival {
    /// Whether units come after their need date, or nobody knows when they come.
    pub(crate) late: bool,
    /// Date of the last units. Absent if nobody knows it.
    pub(crate) last: Option<NaiveDate>,
}

/// Reservations in stock and claims on coming orders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Assignments {
    links: SupplyLinks,
    needs: BTreeMap<NeedKey, Need>,
    coming: BTreeMap<SupplyKey, Vec<Claim>>,
}

impl Assignments {
    /// Returns an open need.
    pub fn need(&self, key: NeedKey) -> Option<&Need> {
        self.needs.get(&key)
    }

    /// Iterates over the open needs in key order.
    pub fn needs(&self) -> impl ExactSizeIterator<Item = (NeedKey, &Need)> {
        self.needs.iter().map(|(key, need)| (*key, need))
    }

    /// Returns the claims on an order. The first claim is served first.
    pub fn claims(&self, supply: SupplyKey) -> &[Claim] {
        self.coming.get(&supply).map_or(&[], Vec::as_slice)
    }

    /// Iterates over the orders with claims in key order.
    pub fn coming(&self) -> impl ExactSizeIterator<Item = (SupplyKey, &[Claim])> {
        self.coming
            .iter()
            .map(|(key, list)| (*key, list.as_slice()))
    }

    /// Returns the open needs of a sale with their open units.
    pub(crate) fn of_sale(&self, sale: SaleId) -> Vec<(NeedKey, Decimal)> {
        self.open_units(NeedKey::Sale(sale, 0)..=NeedKey::Sale(sale, usize::MAX))
    }

    /// Returns the open needs of a planned transfer with their open units.
    pub(crate) fn of_planned_transfer(&self, lot: PlannedOrderId) -> Vec<(NeedKey, Decimal)> {
        self.open_units(
            NeedKey::PlannedTransfer(lot, 0)..=NeedKey::PlannedTransfer(lot, usize::MAX),
        )
    }

    /// Returns the open needs of an ordered transfer with their open units.
    pub(crate) fn of_transfer(&self, id: TransferId) -> Vec<(NeedKey, Decimal)> {
        self.open_units(NeedKey::Transfer(id, 0)..=NeedKey::Transfer(id, usize::MAX))
    }

    fn open_units(&self, keys: RangeInclusive<NeedKey>) -> Vec<(NeedKey, Decimal)> {
        self.needs
            .range(keys)
            .map(|(key, need)| (*key, need.open))
            .collect()
    }

    /// Replaces every assignment by the pegs of a new plan.
    ///
    /// The needs are open, in key order, and each one appears once.
    pub(crate) fn rebuild(
        stock: &mut Stock,
        needs: Vec<NeedRow>,
        mut pegs: Vec<PegRow>,
        links: SupplyLinks,
    ) -> Result<Self, SimError> {
        pegs.sort_unstable_by_key(|row| (row.need, row.supply));
        let mut open = Vec::with_capacity(needs.len());
        let mut claims = Vec::with_capacity(pegs.len());
        let mut pegs = pegs.into_iter().peekable();
        for row in needs {
            let mut need = Need {
                node: row.node,
                rank: row.rank,
                need_date: row.need_date,
                open: row.quantity,
                reserved: Decimal::ZERO,
                soft: Decimal::ZERO,
                suppliers: Vec::new(),
            };
            // The assigned units include coming orders. They end at the open units.
            let mut assigned = Decimal::ZERO;
            while let Some(first) = pegs.next_if(|peg| peg.need == row.key) {
                // Netting can give units of one supply to a need in several passes.
                let mut quantity = first.quantity;
                let mut binding = if links.fixed(first.hard) {
                    quantity
                } else {
                    Decimal::ZERO
                };
                let mut valid = quantity > Decimal::ZERO;
                while let Some(more) =
                    pegs.next_if(|peg| (peg.need, peg.supply) == (first.need, first.supply))
                {
                    valid &= more.quantity > Decimal::ZERO;
                    quantity = add(quantity, more.quantity)?;
                    if links.fixed(more.hard) {
                        binding = add(binding, more.quantity)?;
                    }
                }
                assigned = add(assigned, quantity)?;
                if !valid || assigned > need.open {
                    return Err(error::invalid_plan(format!(
                        "{:?} needs {} units but gets {assigned}",
                        row.key, need.open
                    )));
                }
                match first.supply {
                    PegSupply::Stock => {
                        need.reserved = binding;
                        need.soft = subtract(quantity, binding)?;
                    }
                    PegSupply::Order(supply) => {
                        need.suppliers.push(supply);
                        let claim = Claim {
                            binding,
                            need: row.key,
                            rank: row.rank,
                            quantity,
                            ready: first.ready,
                            late: first.ready > Some(row.need_date),
                        };
                        claims.push((supply, claim));
                    }
                }
            }
            open.push((row.key, need));
        }
        if let Some(peg) = pegs.next() {
            return Err(error::invalid_plan(format!("{:?} is not a need", peg.need)));
        }
        claims.sort_unstable_by_key(|(supply, claim)| (*supply, claim.rank, claim.need));
        let result = Self {
            links,
            // Sorted rows fill a map much faster than single inserts.
            needs: open.into_iter().collect(),
            coming: claims
                .chunk_by(|(a, _), (b, _)| a == b)
                .map(|rows| (rows[0].0, rows.iter().map(|(_, claim)| *claim).collect()))
                .collect(),
        };
        stock.unreserve_all();
        for need in result
            .needs
            .values()
            .filter(|need| !need.reserved.is_zero())
        {
            let free = stock.balance(&need.node).free();
            if need.reserved > free {
                return Err(error::invalid_plan(format!(
                    "{:?} has {free} free units, but the plan uses {}",
                    need.node, need.reserved
                )));
            }
            stock.reserve(&need.node, need.reserved)?;
        }
        Ok(result)
    }

    /// Whether all of these units can be taken together.
    ///
    /// Two needs can share the free units of one node, so check them in one call.
    pub(crate) fn can_take(
        &self,
        stock: &Stock,
        wanted: &[(NeedKey, Decimal)],
    ) -> Result<bool, SimError> {
        if wanted
            .iter()
            .any(|(key, quantity)| self.needs.get(key).is_none_or(|need| *quantity > need.open))
        {
            return Ok(false);
        }
        self.covers(stock, wanted)
    }

    /// Whether these needs find their units now, reserved or free.
    ///
    /// The units can be more than the needs have open.
    pub(crate) fn covers(
        &self,
        stock: &Stock,
        wanted: &[(NeedKey, Decimal)],
    ) -> Result<bool, SimError> {
        let mut from_free = BTreeMap::<&PoolNodeKey, Decimal>::new();
        for (key, quantity) in wanted {
            let Some(need) = self.needs.get(key) else {
                missing(*key);
            };
            if *quantity > need.reserved {
                let total = from_free.entry(&need.node).or_default();
                *total = add(*total, subtract(*quantity, need.reserved)?)?;
            }
        }
        let mut nodes = from_free.iter();
        Ok(nodes.all(|(node, quantity)| *quantity <= stock.balance(node).free()))
    }

    /// Returns the units of a need that nobody brings.
    pub(crate) fn uncovered(&self, key: NeedKey) -> Result<Decimal, SimError> {
        let Some(need) = self.needs.get(&key) else {
            missing(key);
        };
        let rest = subtract(subtract(need.open, need.reserved)?, need.soft)?;
        self.claims_of(key)
            .try_fold(rest, |rest, (_, claim)| subtract(rest, claim.quantity))
    }

    /// Iterates over the claims of a need in the order of their orders.
    pub(crate) fn claims_of(&self, key: NeedKey) -> impl Iterator<Item = (SupplyKey, &Claim)> {
        let suppliers = self.needs.get(&key).map(|need| need.suppliers.as_slice());
        let suppliers = suppliers.unwrap_or_default().iter();
        suppliers.filter_map(move |supply| {
            let mut claims = self.claims(*supply).iter();
            Some((*supply, claims.find(|claim| claim.need == key)?))
        })
    }

    pub(crate) fn shared(&self) -> bool {
        self.links == SupplyLinks::Shared
    }

    // A lost unit can be replaced only once. Count the units already credited
    // to other needs, even though the first consumer can still take them.
    pub(crate) fn spare(&self, stock: &Stock, node: &PoolNodeKey) -> Result<Decimal, SimError> {
        let free = stock.balance(node).free();
        if !self.shared() {
            return Ok(free);
        }
        let mut same = self.needs.values().filter(|n| n.node.as_ref() == node);
        let rest = same.try_fold(free, |left, n| subtract(left, n.soft))?;
        Ok(rest.max(Decimal::ZERO))
    }

    /// Credits spare stock against a loss and returns the quantity covered.
    pub(crate) fn cover(
        &mut self,
        stock: &mut Stock,
        key: NeedKey,
        most: Decimal,
    ) -> Result<Decimal, SimError> {
        let uncovered = self.uncovered(key)?;
        let spare = self.spare(stock, &self.needs[&key].node)?;
        let Some(need) = self.needs.get_mut(&key) else {
            missing(key);
        };
        let units = most.min(uncovered).min(spare);
        if units <= Decimal::ZERO {
            return Ok(Decimal::ZERO);
        }
        if self.links == SupplyLinks::Shared {
            need.soft = add(need.soft, units)?;
        } else {
            stock.reserve(&need.node, units)?;
            need.reserved = add(need.reserved, units)?;
        }
        Ok(units)
    }

    // Takes units from the claims of a need. The late ones lose them first, and among equal
    // ones the last order. The need keeps its open units.
    fn drop_claims(
        &mut self,
        key: NeedKey,
        quantity: Decimal,
        only_late: bool,
    ) -> Result<(), SimError> {
        let claims = self.claims_of(key);
        let mut rows: Vec<_> = claims.map(|(supply, claim)| (claim.late, supply)).collect();
        rows.sort_unstable();
        let mut over = quantity;
        for (late, supply) in rows.into_iter().rev() {
            if over <= Decimal::ZERO || only_late && !late {
                break;
            }
            let Some(claims) = self.coming.get_mut(&supply) else {
                continue;
            };
            for claim in claims.iter_mut().filter(|claim| claim.need == key) {
                let units = over.min(claim.quantity);
                claim.quantity = subtract(claim.quantity, units)?;
                claim.binding = claim.binding.min(claim.quantity);
                over = subtract(over, units)?;
            }
            if claims.iter().any(|claim| claim.quantity.is_zero()) {
                claims.retain(|claim| !claim.quantity.is_zero());
                if claims.is_empty() {
                    self.coming.remove(&supply);
                }
                if let Some(need) = self.needs.get_mut(&key) {
                    need.suppliers.retain(|row| *row != supply);
                }
            }
        }
        Ok(())
    }

    /// Returns when the last units of these needs come.
    pub(crate) fn arrival(&self, needs: &[NeedKey]) -> Result<PartsArrival, SimError> {
        let mut found = PartsArrival {
            late: false,
            last: Some(NaiveDate::MIN),
        };
        for key in needs {
            if self.uncovered(*key)? > Decimal::ZERO {
                found.last = None;
            }
            for (_, claim) in self.claims_of(*key) {
                found.late |= claim.late;
                found.last = found.last.zip(claim.ready).map(|(a, b)| a.max(b));
            }
        }
        found.late |= found.last.is_none();
        Ok(found)
    }

    /// Lets the units of an order come some days earlier for each need, but not before its
    /// need date. Without a number of days, all of them come at the need date or before it.
    pub(crate) fn hasten(&mut self, supply: SupplyKey, days: Option<Days>) {
        for claim in self.coming.get_mut(&supply).into_iter().flatten() {
            let Some(need) = self.needs.get(&claim.need) else {
                missing(claim.need);
            };
            let date = match (days, claim.ready) {
                (None, _) => need.need_date,
                (Some(days), Some(ready)) => {
                    let date = ready.checked_sub_days(days).unwrap_or(ready);
                    date.max(need.need_date)
                }
                (Some(_), None) => continue,
            };
            if claim.ready.is_none_or(|ready| ready > date) {
                claim.ready = Some(date);
                claim.late = date > need.need_date;
            }
        }
    }

    /// Takes late units from the claims of a need, so nobody brings them any more.
    pub(crate) fn drop_late(&mut self, key: NeedKey, quantity: Decimal) -> Result<(), SimError> {
        self.drop_claims(key, quantity, true)
    }

    /// Gives units of a need to another need of the same node, first the reserved ones and then
    /// the claims, the late ones last. Two parts of one order can share their units so.
    pub(crate) fn hand_over(
        &mut self,
        from: NeedKey,
        to: NeedKey,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let Some(giver) = self.needs.get_mut(&from) else {
            missing(from);
        };
        let reserved = quantity.min(giver.reserved);
        giver.reserved = subtract(giver.reserved, reserved)?;
        let soft = subtract(quantity, reserved)?.min(giver.soft);
        giver.soft = subtract(giver.soft, soft)?;
        let node = giver.node.clone();
        let Some(taker) = self.needs.get_mut(&to) else {
            missing(to);
        };
        assert_eq!(taker.node, node, "{from:?} and {to:?} need other parts");
        taker.reserved = add(taker.reserved, reserved)?;
        let (rank, need_date) = (taker.rank, taker.need_date);
        taker.soft = add(taker.soft, soft)?;
        let mut rest = subtract(subtract(quantity, reserved)?, soft)?;
        let claims = self.claims_of(from);
        let mut rows: Vec<_> = claims.map(|(supply, claim)| (supply, *claim)).collect();
        rows.sort_by_key(|(supply, claim)| (claim.late, *supply));
        for (supply, claim) in rows {
            let units = rest.min(claim.quantity);
            if units.is_zero() {
                break;
            }
            rest = subtract(rest, units)?;
            let binding = units.min(claim.binding);
            let claims = self.coming.entry(supply).or_default();
            for row in claims.iter_mut().filter(|row| row.need == from) {
                row.quantity = subtract(row.quantity, units)?;
                row.binding = subtract(row.binding, binding)?;
            }
            if let Some(row) = claims.iter_mut().find(|row| row.need == to) {
                row.quantity = add(row.quantity, units)?;
                row.binding = add(row.binding, binding)?;
            } else {
                claims.push(Claim {
                    binding,
                    need: to,
                    rank,
                    quantity: units,
                    ready: claim.ready,
                    late: claim.ready > Some(need_date),
                });
                claims.sort_unstable_by_key(|row| (row.rank, row.need));
                if let Some(need) = self.needs.get_mut(&to) {
                    need.suppliers.push(supply);
                    need.suppliers.sort_unstable();
                }
            }
            if units == claim.quantity {
                claims.retain(|row| row.need != from);
                if let Some(need) = self.needs.get_mut(&from) {
                    need.suppliers.retain(|row| *row != supply);
                }
            }
        }
        Ok(())
    }

    /// Takes units, first the reserved ones, and closes each need that is served.
    ///
    /// The caller has checked all needs of one job, transfer or sale with [Self::can_take].
    pub(crate) fn take(
        &mut self,
        stock: &mut Stock,
        key: NeedKey,
        issue: Issue,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let Some(need) = self.needs.get_mut(&key) else {
            missing(key);
        };
        assert!(
            quantity <= need.open,
            "{key:?} needs {} units, not {quantity}",
            need.open
        );
        let reserved = quantity.min(need.reserved);
        stock.unreserve(&need.node, reserved)?;
        stock.issue(&need.node, issue, quantity)?;
        need.reserved = subtract(need.reserved, reserved)?;
        need.open = subtract(need.open, quantity)?;
        if need.open.is_zero() {
            self.close(key);
        }
        Ok(())
    }

    // Units of coming orders that belonged to this need are free when they arrive.
    fn close(&mut self, key: NeedKey) {
        let Some(need) = self.needs.remove(&key) else {
            missing(key);
        };
        for supply in need.suppliers {
            if let Some(claims) = self.coming.get_mut(&supply) {
                claims.retain(|claim| claim.need != key);
                if claims.is_empty() {
                    self.coming.remove(&supply);
                }
            }
        }
    }

    /// Gives units that just became usable to the claims on their order.
    ///
    /// If fewer units arrive than planned, the first claims get them. What is
    /// left is free. The order has no claims afterward.
    pub(crate) fn arrive(
        &mut self,
        stock: &mut Stock,
        supply: SupplyKey,
        node: &Arc<PoolNodeKey>,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let mut rest = quantity;
        for claim in self.coming.remove(&supply).unwrap_or_default() {
            let Some(need) = self.needs.get_mut(&claim.need) else {
                missing(claim.need);
            };
            assert_eq!(need.node, *node, "{supply:?} arrives at another node");
            let given = claim
                .quantity
                .min(subtract(need.open, need.reserved)?)
                .min(rest);
            let reserved = given.min(claim.binding);
            stock.reserve(node, reserved)?;
            need.reserved = add(need.reserved, reserved)?;
            need.soft = add(need.soft, subtract(given, reserved)?)?;
            need.suppliers.retain(|key| *key != supply);
            rest = subtract(rest, given)?;
        }
        Ok(())
    }

    /// Lowers the claims on an order to the units that it still brings.
    ///
    /// The last claims lose their units first. Returns these claims with the units that they
    /// lost, in their order.
    pub(crate) fn cut(
        &mut self,
        supply: SupplyKey,
        quantity: Decimal,
    ) -> Result<Vec<Claim>, SimError> {
        let mut rows = Vec::new();
        let Some(claims) = self.coming.get_mut(&supply) else {
            return Ok(rows);
        };
        let mut claimed = claims.iter();
        let claimed = claimed.try_fold(Decimal::ZERO, |sum, claim| add(sum, claim.quantity))?;
        let mut over = subtract(claimed, quantity)?;
        while over > Decimal::ZERO
            && let Some(last) = claims.last_mut()
        {
            let lost = over.min(last.quantity);
            let binding = last.binding;
            over = subtract(over, lost)?;
            last.quantity = subtract(last.quantity, lost)?;
            last.binding = last.binding.min(last.quantity);
            rows.push(Claim {
                binding: subtract(binding, last.binding)?,
                quantity: lost,
                ..*last
            });
            if last.quantity.is_zero() {
                let Some(need) = self.needs.get_mut(&last.need) else {
                    missing(last.need);
                };
                need.suppliers.retain(|key| *key != supply);
                claims.pop();
            }
        }
        if claims.is_empty() {
            self.coming.remove(&supply);
        }
        rows.reverse();
        Ok(rows)
    }

    // A line already issued can need more after an operation ends.
    // It has no claim on reserved stock until the next plan.
    pub(crate) fn reopen(
        &mut self,
        key: NeedKey,
        node: Arc<PoolNodeKey>,
        need_date: NaiveDate,
        open: Decimal,
    ) {
        let old = self.needs.insert(
            key,
            Need {
                node,
                rank: ReqId(u64::MAX),
                need_date,
                open,
                reserved: Decimal::ZERO,
                soft: Decimal::ZERO,
                suppliers: Vec::new(),
            },
        );
        assert!(old.is_none(), "{key:?} already has an open need");
    }

    /// Changes the units of a need. Reserved units above the new number become free.
    ///
    /// Units of coming orders above it have no owner any more. The late claims end first.
    pub(crate) fn resize(
        &mut self,
        stock: &mut Stock,
        key: NeedKey,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        let Some(need) = self.needs.get_mut(&key) else {
            missing(key);
        };
        if need.reserved > quantity {
            stock.unreserve(&need.node, subtract(need.reserved, quantity)?)?;
            need.reserved = quantity;
        }
        need.soft = need.soft.min(subtract(quantity, need.reserved)?);
        need.open = quantity;
        if quantity.is_zero() {
            self.close(key);
            return Ok(());
        }
        let over = -self.uncovered(key)?;
        self.drop_claims(key, over, false)
    }

    /// Gives a need its new key when a planned order becomes real.
    pub(crate) fn rename_need(&mut self, old: NeedKey, new: NeedKey) {
        let Some(need) = self.needs.remove(&old) else {
            missing(old);
        };
        for supply in &need.suppliers {
            for claim in self.coming.get_mut(supply).into_iter().flatten() {
                if claim.need == old {
                    claim.need = new;
                }
            }
        }
        let previous = self.needs.insert(new, need);
        assert!(previous.is_none(), "{new:?} exists already");
    }

    /// Gives a coming order its new key when a planned order becomes real.
    pub(crate) fn rename_supply(&mut self, old: SupplyKey, new: SupplyKey) {
        let Some(claims) = self.coming.remove(&old) else {
            return;
        };
        for claim in &claims {
            let Some(need) = self.needs.get_mut(&claim.need) else {
                missing(claim.need);
            };
            for supplier in &mut need.suppliers {
                if *supplier == old {
                    *supplier = new;
                }
            }
            need.suppliers.sort_unstable();
        }
        let previous = self.coming.insert(new, claims);
        assert!(previous.is_none(), "{new:?} exists already");
    }

    /// Checks that reservations and claims agree with each other and with the stock.
    ///
    /// # Panics
    ///
    /// Panics at the first difference, because it shows a program error.
    pub(crate) fn check(&self, stock: &Stock) {
        let mut reserved = BTreeMap::<&PoolNodeKey, Decimal>::new();
        let mut pairs = BTreeSet::new();
        for (key, need) in &self.needs {
            assert!(
                Decimal::ZERO <= need.reserved
                    && need.reserved <= need.open
                    && need.open > Decimal::ZERO,
                "{key:?} is impossible: {need:?}"
            );
            *reserved.entry(&need.node).or_default() += need.reserved;
            pairs.extend(need.suppliers.iter().map(|supply| (*supply, *key)));
        }
        for (node, balance) in stock.iter() {
            assert_eq!(
                reserved.remove(node).unwrap_or_default(),
                balance.reserved(),
                "the reservations of {node:?} do not match its stock"
            );
        }
        assert!(
            reserved.values().all(Decimal::is_zero),
            "units are reserved in a node without stock: {reserved:?}"
        );
        for (supply, claims) in &self.coming {
            assert!(!claims.is_empty(), "{supply:?} has an empty list of claims");
            assert!(
                claims.is_sorted_by_key(|claim| claim.rank),
                "the claims on {supply:?} are not in order"
            );
            for claim in claims {
                assert!(
                    pairs.remove(&(*supply, claim.need)),
                    "{:?} does not know its claim on {supply:?}",
                    claim.need
                );
            }
        }
        assert!(
            pairs.is_empty(),
            "needs wait for orders without a claim: {pairs:?}"
        );
    }
}

#[expect(clippy::panic, reason = "a wrong key is a program error")]
#[track_caller]
fn missing(key: NeedKey) -> ! {
    panic!("{key:?} is not an open need")
}

/// Place in the line of a sale that no plan knows.
///
/// All other needs come before it. So a schedule gives such a sale no units that another need
/// lacks, and lost units never count for it before a need of the plan.
pub const UNKNOWN_SALE: ReqId = ReqId(u64::MAX);

/// One leaf requirement of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedRow {
    /// Need in the factory.
    pub key: NeedKey,
    /// Item, site and pool of the units.
    pub node: Arc<PoolNodeKey>,
    /// Requirement in the plan, which also gives the order of the claims.
    pub rank: ReqId,
    /// Date on which the need takes its units.
    pub need_date: NaiveDate,
    /// Units needed.
    pub quantity: Decimal,
}

/// Units that a plan gives to a need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PegRow {
    /// Whether these units belong exclusively to the need.
    pub hard: bool,
    /// Need that gets the units.
    pub need: NeedKey,
    /// Stock or order that brings them.
    pub supply: PegSupply,
    /// Units assigned.
    pub quantity: Decimal,
    /// Date on which MRP expects the units of an order. Absent for stock, and if nobody
    /// knows the date.
    pub ready: Option<NaiveDate>,
}

/// A planned order with everything that the factory needs to make it real.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedLot {
    /// Material dates fixed by the plan that created this order.
    pub mrp_dates: mrp_core::MrpDates,
    /// Number in the current plan.
    pub id: PlannedOrderId,
    /// Item, receiving site and pool.
    pub node: Arc<PoolNodeKey>,
    /// Source of the lot.
    pub item_source_id: ExtKey,
    /// Purchase, work or transfer.
    pub order_type: OrderType,
    /// Vendor of a purchase.
    pub vendor_id: Option<ExtKey>,
    /// BOM revision of a work order.
    pub bom_revision_id: Option<ExtKey>,
    /// Units started. Equal to the quantity for purchases and transfers.
    pub start_qty: Decimal,
    /// Good units planned.
    pub quantity: Decimal,
    /// Date on which the work starts, the purchase is placed or the transfer leaves.
    pub release_date: NaiveDate,
    /// Planned receipt before goods processing.
    pub receipt_date: NaiveDate,
    /// Planned date after goods processing.
    pub available_date: NaiveDate,
    /// Date on which the units are usable if all parts come as MRP expects. Absent if nobody knows it.
    pub projected_date: Option<NaiveDate>,
    /// First lot of the split. Purchases and transfers leave together.
    pub group: PlannedOrderId,
    /// Position in the lots of one split, from one. It gives equal lots their order in the scheduler.
    pub split_index: u32,
    /// Hours of each operation of a work order. Absent if MRP planned it without hours.
    pub booked: Option<Vec<BookedOperation>>,
    /// Days by which missing hours delay the lot, and the first work center without them.
    pub capacity_delay: Option<(u32, ExtKey)>,
    /// Due time in the scheduler. Only work orders have one.
    pub due_at: Option<SchedTime>,
    /// Number of operations of a work order, otherwise zero.
    pub operations: usize,
    /// Parts of a work order in requirement order.
    pub lines: Vec<LotLine>,
}

impl PlannedLot {
    // The factory sorts the lines when it takes over the plan.
    pub(crate) fn line(&self, requirement: ReqId) -> Option<&LotLine> {
        self.lines
            .binary_search_by_key(&requirement, |line| line.requirement)
            .ok()
            .map(|index| &self.lines[index])
    }
}

/// One part of a planned lot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LotLine {
    /// Leaf requirement in the current plan.
    pub requirement: ReqId,
    /// Item, site and pool of the part.
    pub node: Arc<PoolNodeKey>,
    /// Position of the operation that uses the part.
    pub operation: usize,
    /// BOM line keys from the lot to the part, one for each level.
    pub path: Vec<Arc<str>>,
    /// Date on which the lot needs the part.
    pub need_date: NaiveDate,
    /// Planned units including component loss.
    pub quantity: Decimal,
}

/// The part of a plan that the factory uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewPlan {
    /// Which assignments reserve units in the factory.
    pub links: SupplyLinks,
    /// Planned orders in any order.
    pub lots: Vec<PlannedLot>,
    /// Open needs in any order.
    pub needs: Vec<NeedRow>,
    /// Assignments in any order.
    pub pegs: Vec<PegRow>,
}

/// Operations and parts of every BOM revision.
///
/// Each plan looks up every part, so these maps are hash maps. Nothing
/// reads them in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routes {
    /// Number of active operations of each revision.
    pub operations: HashMap<ExtKey, usize>,
    /// Every BOM line by its identifier.
    pub lines: HashMap<ExtKey, RouteLine>,
}

/// Place of a BOM line in its route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteLine {
    /// Revision that contains the line.
    pub bom_revision_id: ExtKey,
    /// Position of the operation that uses the part.
    pub operation: usize,
    /// Business key of the line. An empty key falls back to the identifier.
    pub durable_key: Arc<str>,
}

fn slot(id: u64) -> Result<usize, SimError> {
    id.checked_sub(1)
        .and_then(|slot| usize::try_from(slot).ok())
        .ok_or_else(|| error::invalid_plan(format!("{id} is not a run number")))
}

/// Reads the orders, needs and assignments of a plan for this factory.
///
/// Every requirement without children is one need, as in firming. The
/// caller gives the due time of each planned work order, so the rule of the
/// scheduler stays in one place.
///
/// # Errors
///
/// Returns an error if the plan names a sale, job, order or BOM line that the
/// factory does not know, or if the caller cannot find a due time.
///
/// The lots have no hours. The planner adds them.
pub fn read_plan(
    plan: &CompactPlanningResult<'_>,
    world: &World,
    routes: &Routes,
    links: SupplyLinks,
    mut due_at: impl FnMut(&PlannedOrderView<'_>) -> Result<SchedTime, SimError>,
) -> Result<NewPlan, SimError> {
    let mut nodes = NodeCache::default();
    let mut lots = Vec::with_capacity(plan.planned_orders().len());
    for order in plan.planned_orders() {
        let work = order.order_type == OrderType::Work;
        let operations = match order.bom_revision_id.filter(|_| work) {
            Some(revision) => *routes.operations.get(revision).ok_or_else(|| {
                error::invalid_plan(format!("BOM revision {} has no route", revision.0))
            })?,
            None => 0,
        };
        lots.push(PlannedLot {
            id: order.id,
            node: nodes.share(order.node),
            item_source_id: order.item_source_id.clone(),
            order_type: order.order_type,
            vendor_id: order.vendor_id.cloned(),
            bom_revision_id: order.bom_revision_id.cloned(),
            start_qty: order.start_qty,
            quantity: order.quantity,
            release_date: order.release_date,
            receipt_date: order.receipt_date,
            available_date: order.available_date,
            projected_date: order.projected_available_date,
            mrp_dates: order
                .mrp_start_date
                .zip(order.mrp_due_date)
                .map(|(start, due)| mrp_core::MrpDates { start, due })
                .ok_or_else(|| {
                    error::invalid_plan(format!("missing material dates for {:?}", order.id))
                })?,
            group: PlannedOrderId(order.id.0 - u64::from(order.split_index - 1)),
            split_index: order.split_index,
            booked: None,
            capacity_delay: None,
            due_at: if work { Some(due_at(&order)?) } else { None },
            operations,
            lines: Vec::new(),
        });
    }

    for delay in plan.capacity_delays() {
        if let Some(lot) = lots.get_mut(slot(delay.planned_order_id.0)?) {
            lot.capacity_delay = Some((delay.days, delay.work_center_id.clone()));
        }
    }

    let count = plan.requirements().len();
    let mut parents = vec![false; count];
    for parent in plan.requirements().filter_map(|r| r.parent_requirement_id) {
        parents[slot(parent.0)?] = true;
    }
    let mut pegged = vec![false; count];
    for peg in plan.peggings() {
        pegged[slot(peg.requirement_id.0)?] = true;
    }

    let mut keys = vec![None; count];
    // A phantom gives one demand several leaves.
    let mut sale_items = BTreeMap::<SaleId, usize>::new();
    let mut transfer_items = BTreeMap::<PlannedOrderId, usize>::new();
    let mut ordered_items = BTreeMap::<TransferId, usize>::new();
    let mut needs = Vec::new();
    for (index, row) in plan.requirements().enumerate() {
        // A phantom without parts has no children, no pegs and nothing uncovered.
        if parents[index] || !(pegged[index] || row.uncovered_qty > Decimal::ZERO) {
            continue;
        }
        let node = nodes.share(row.node);
        let unknown = || error::invalid_plan(format!("the factory has no {:?}", row.demand));
        let key = match &*row.demand {
            DemandRef::PlannedWorkOrder(id) => {
                let lot = lots.get_mut(slot(id.0)?).ok_or_else(unknown)?;
                lot.lines
                    .push(lot_line(plan, routes, lot, &row, node.clone())?);
                NeedKey::PlannedLine(*id, row.id)
            }
            DemandRef::PlannedTransferOrder(id) => {
                NeedKey::PlannedTransfer(*id, next_item(&mut transfer_items, *id))
            }
            demand @ DemandRef::WorkOrderOperationLine(_) => {
                let (job, line) = job_line(demand).ok_or_else(unknown)?;
                NeedKey::JobLine(job, line)
            }
            demand @ (DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_)) => {
                let sale = world.sale_id(demand).ok_or_else(unknown)?;
                NeedKey::Sale(sale, next_item(&mut sale_items, sale))
            }
            DemandRef::Forecast(_) => NeedKey::Other(row.id),
            DemandRef::TransferOrderLine(id) => {
                let id = TransferId::from_key(id).ok_or_else(unknown)?;
                NeedKey::Transfer(id, next_item(&mut ordered_items, id))
            }
            DemandRef::FirmPlannedOrderLine(_) => return Err(unknown()),
        };
        keys[index] = Some(key);
        needs.push(NeedRow {
            key,
            node,
            rank: row.id,
            need_date: row.need_date,
            quantity: row.required_qty,
        });
    }

    let mut pegs = Vec::with_capacity(plan.peggings().len());
    for peg in plan.peggings() {
        let need = keys[slot(peg.requirement_id.0)?].ok_or_else(|| {
            error::invalid_plan(format!("{:?} has pegs and parts", peg.requirement_id))
        })?;
        let supply = PegSupply::from_ref(&peg.supply)
            .ok_or_else(|| error::invalid_plan(format!("the factory has no {:?}", peg.supply)))?;
        pegs.push(PegRow {
            hard: peg.pegging_type == mrp_core::PeggingType::Hard,
            need,
            supply,
            quantity: peg.pegged_qty,
            ready: peg.effective_avail_date,
        });
    }
    Ok(NewPlan {
        links,
        lots,
        needs,
        pegs,
    })
}

// Returns the zero-based position of the next leaf of a demand.
fn next_item<K: Ord>(items: &mut BTreeMap<K, usize>, key: K) -> usize {
    let count = items.entry(key).or_default();
    *count += 1;
    *count - 1
}

// A line of another revision belongs to a phantom. Its parts go to the first
// operation, as in conversion.
fn lot_line(
    plan: &CompactPlanningResult<'_>,
    routes: &Routes,
    lot: &PlannedLot,
    leaf: &RequirementView<'_>,
    node: Arc<PoolNodeKey>,
) -> Result<LotLine, SimError> {
    let route = |id: &ExtKey| {
        routes
            .lines
            .get(id)
            .ok_or_else(|| error::invalid_plan(format!("BOM line {} has no route", id.0)))
    };
    let mut path = Vec::new();
    let mut operation = 0;
    let mut line = leaf.bom_operation_line_id;
    let mut parent = leaf.parent_requirement_id;
    loop {
        if let Some(id) = line {
            let found = route(id)?;
            if path.is_empty() && Some(&found.bom_revision_id) == lot.bom_revision_id.as_ref() {
                operation = found.operation;
            }
            path.push(if found.durable_key.is_empty() {
                id.0.as_str().into()
            } else {
                found.durable_key.clone()
            });
        }
        let Some(id) = parent else { break };
        let above = plan.requirement_at(slot(id.0)?);
        line = above.bom_operation_line_id;
        parent = above.parent_requirement_id;
    }
    path.reverse();
    Ok(LotLine {
        requirement: leaf.id,
        node,
        operation,
        path,
        need_date: leaf.need_date,
        quantity: leaf.required_qty,
    })
}

// Rows of one pool follow each other, so most lookups hit the last node.
#[derive(Default)]
struct NodeCache {
    last: Option<Arc<PoolNodeKey>>,
    nodes: BTreeSet<Arc<PoolNodeKey>>,
}

impl NodeCache {
    fn share(&mut self, node: &PoolNodeKey) -> Arc<PoolNodeKey> {
        if let Some(last) = self.last.as_ref().filter(|last| ***last == *node) {
            return last.clone();
        }
        let shared = self.nodes.get(node).cloned().unwrap_or_else(|| {
            let shared = Arc::new(node.clone());
            self.nodes.insert(shared.clone());
            shared
        });
        self.last = Some(shared.clone());
        shared
    }
}
