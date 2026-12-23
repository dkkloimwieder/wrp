//! Planned supplies need only a local ID. Other keys are shared within the pool.

use std::{borrow::Cow, collections::BTreeSet, sync::Arc};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::{ExtKey, Pegging, PeggingType, PlannedOrderId, ReqId, SupplyRef};

#[derive(Debug, Clone)]
pub(crate) enum Supply {
    Planned(PlannedOrderId),
    Other(Arc<SupplyRef>),
    Reserved(Box<(Arc<SupplyRef>, ExtKey)>),
}

#[derive(Debug)]
pub(crate) struct Peg {
    pub(crate) requirement_id: ReqId,
    pub(crate) supply: Supply,
    pub(crate) effective_avail_date: Option<NaiveDate>,
    pub(crate) supply_uncertain: bool,
    pub(crate) pegged_qty: Decimal,
    pub(crate) late: bool,
}

const _: () = assert!(size_of::<Peg>() <= 48);

impl Peg {
    pub(crate) fn new(p: Pegging, keys: &mut BTreeSet<Arc<SupplyRef>>) -> Self {
        let supply = match p.supply {
            SupplyRef::Planned(id) => Supply::Planned(id),
            key => {
                let key = keys.get(&key).cloned().unwrap_or_else(|| {
                    let key = Arc::new(key);
                    keys.insert(key.clone());
                    key
                });
                match p.allocation_line_id {
                    Some(line) => Supply::Reserved(Box::new((key, line))),
                    None => Supply::Other(key),
                }
            }
        };
        Self {
            requirement_id: p.requirement_id,
            supply,
            effective_avail_date: p.effective_avail_date,
            supply_uncertain: p.supply_uncertain,
            pegged_qty: p.pegged_qty,
            late: p.late,
        }
    }

    pub(crate) fn supply(&self) -> Cow<'_, SupplyRef> {
        match &self.supply {
            Supply::Planned(id) => Cow::Owned(SupplyRef::Planned(*id)),
            Supply::Other(key) => Cow::Borrowed(key),
            Supply::Reserved(pair) => Cow::Borrowed(&pair.0),
        }
    }

    pub(crate) fn hard(&self) -> bool {
        matches!(self.supply, Supply::Reserved(_))
    }

    pub(crate) fn view(&self) -> PeggingView<'_> {
        let (pegging_type, allocation_line_id) = match &self.supply {
            Supply::Reserved(pair) => (PeggingType::Hard, Some(&pair.1)),
            _ => (PeggingType::Soft, None),
        };
        PeggingView {
            requirement_id: self.requirement_id,
            pegging_type,
            allocation_line_id,
            supply: self.supply(),
            effective_avail_date: self.effective_avail_date,
            supply_uncertain: self.supply_uncertain,
            pegged_qty: self.pegged_qty,
            late: self.late,
        }
    }
}

/// One assignment borrowing its supply and allocation keys.
#[derive(Debug, Serialize)]
pub struct PeggingView<'a> {
    /// Requirement receiving this quantity.
    pub requirement_id: ReqId,
    /// Hard reservation or soft planning assignment.
    pub pegging_type: PeggingType,
    /// Original allocation line for hard pegs only.
    pub allocation_line_id: Option<&'a ExtKey>,
    /// Supply type, supply key and individual inventory key as applicable.
    pub supply: Cow<'a, SupplyRef>,
    /// Settled date, absent for immediately usable stock or uncertain supply.
    pub effective_avail_date: Option<NaiveDate>,
    /// Distinguishes unknown availability from immediately usable stock.
    pub supply_uncertain: bool,
    /// Assigned quantity in family base units.
    pub pegged_qty: Decimal,
    /// Whether known availability falls after need.
    pub late: bool,
}

impl<'a> From<&'a Pegging> for PeggingView<'a> {
    fn from(r: &'a Pegging) -> Self {
        Self {
            requirement_id: r.requirement_id,
            pegging_type: r.pegging_type,
            allocation_line_id: r.allocation_line_id.as_ref(),
            supply: Cow::Borrowed(&r.supply),
            effective_avail_date: r.effective_avail_date,
            supply_uncertain: r.supply_uncertain,
            pegged_qty: r.pegged_qty,
            late: r.late,
        }
    }
}

impl From<PeggingView<'_>> for Pegging {
    fn from(r: PeggingView<'_>) -> Self {
        Self {
            requirement_id: r.requirement_id,
            pegging_type: r.pegging_type,
            allocation_line_id: r.allocation_line_id.cloned(),
            supply: r.supply.into_owned(),
            effective_avail_date: r.effective_avail_date,
            supply_uncertain: r.supply_uncertain,
            pegged_qty: r.pegged_qty,
            late: r.late,
        }
    }
}
