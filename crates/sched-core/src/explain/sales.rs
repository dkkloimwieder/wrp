//! The end of each sale and the supply that decides it.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use super::shop::Shop;
use super::{ExplainContext, Holder, Sale, SaleResult, SaleTimes};
use crate::material::Supply;
use crate::{OrderRef, SchedTime, TransferRef, duration};

const DAY_S: u64 = 86_400;

/// Finds the end of each sale and the supply that decides it.
pub(super) fn all(supplies: &Supplies<'_>) -> Vec<SaleResult> {
    let sales = supplies.context.sales.iter();
    sales
        .enumerate()
        .map(|(i, sale)| supplies.sale(i, sale))
        .collect()
}

/// Finds the supplies of the sales in the schedule.
#[derive(Debug)]
pub(super) struct Supplies<'a> {
    shop: &'a Shop<'a>,
    context: &'a ExplainContext<'a>,
    external: BTreeMap<(usize, usize), SchedTime>,
    // Only lookups use these maps, so their order does not matter.
    orders: HashMap<&'a OrderRef, usize>,
    transfers: HashMap<&'a TransferRef, usize>,
    ejected: BTreeMap<&'a Supply, usize>,
}

impl<'a> Supplies<'a> {
    pub(super) fn new(
        shop: &'a Shop<'a>,
        context: &'a ExplainContext<'a>,
        external: BTreeMap<(usize, usize), SchedTime>,
    ) -> Self {
        let orders = shop.orders.iter();
        let transfers = shop.transfers.iter().enumerate();
        let ejected = shop.ejected.iter().enumerate();
        Self {
            external,
            orders: orders
                .map(|o| (&o.input.order_ref, o.operations.end - 1))
                .collect(),
            transfers: transfers.map(|(i, t)| (&t.transfer_ref, i)).collect(),
            ejected: ejected.map(|(i, &(_, supply))| (supply, i)).collect(),
            shop,
            context,
        }
    }

    fn holder(&self, supply: &Supply) -> Option<Holder> {
        let known = match supply {
            Supply::Order(id) => self.orders.get(id).copied().map(Holder::Operation),
            Supply::Transfer(id) => self.transfers.get(id).copied().map(Holder::Transfer),
            Supply::Inventory | Supply::External => None,
        };
        known.or_else(|| self.ejected.get(supply).copied().map(Holder::Ejected))
    }

    /// Returns when the goods of a supply are usable.
    ///
    fn usable_at(
        &self,
        holder: Holder,
        end: impl Fn(usize) -> Option<SchedTime>,
    ) -> Option<SchedTime> {
        match holder {
            Holder::Operation(index) => end(index),
            Holder::Transfer(index) => {
                let arrival_at = end(self.shop.operations.len() + index)?;
                let transfer = self.shop.transfers[index];
                let days = self
                    .context
                    .receiving_days
                    .get(&transfer.dst_site_location_id);
                duration::apply_lag(
                    arrival_at,
                    self.context.goods_processing.get(&transfer.transfer_ref)?,
                    days.map(Vec::as_slice).unwrap_or_default(),
                    self.shop.horizon,
                )
            }
            Holder::Part(_) | Holder::Ejected(_) => None,
        }
    }

    fn sale(&self, i: usize, sale: &Sale) -> SaleResult {
        let supplies: Vec<_> = sale
            .supplies
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let last = self.holder(&row.supply);
                let usable_at = self.external.get(&(i, index)).copied().or_else(|| {
                    last.and_then(|holder| self.usable_at(holder, |index| self.shop.end(index)))
                });
                (index, last, usable_at.map(|at| (at, row.need_end_at)))
            })
            .collect();
        // Work comes first, then ejected supplies and then unknown ones.
        let first = supplies
            .iter()
            .filter(|(_, _, times)| times.is_none())
            .min_by_key(|(_, last, _)| (last.is_none(), *last));
        if let Some(&(supply, last, _)) = first {
            return SaleResult {
                supply,
                last,
                times: None,
            };
        }
        let latest = supplies
            .iter()
            .filter_map(|&(supply, last, times)| {
                let (usable_at, need_end_at) = times?;
                Some((
                    supply,
                    last,
                    usable_at,
                    usable_at.0.saturating_sub(need_end_at.0),
                ))
            })
            .min_by_key(|&(_, last, _, delay)| (Reverse(delay), last));
        let Some((supply, last, usable_at, delay)) = latest else {
            unreachable!("each sale has a supply");
        };
        let late_s = u64::try_from(delay).unwrap_or(0);
        SaleResult {
            supply,
            last,
            times: Some(SaleTimes {
                usable_at,
                late_s,
                late_days: late_days(late_s),
            }),
        }
    }

    /// Returns the seconds late of a sale for other ends of the work.
    pub(super) fn late_s(
        &self,
        sale: usize,
        end: impl Fn(usize) -> Option<SchedTime>,
    ) -> Option<u64> {
        let mut late_s = 0;
        for (i, row) in self.context.sales[sale].supplies.iter().enumerate() {
            let usable_at = self
                .external
                .get(&(sale, i))
                .copied()
                .or_else(|| self.usable_at(self.holder(&row.supply)?, &end))?;
            let delay = usable_at.0.saturating_sub(row.need_end_at.0);
            late_s = late_s.max(u64::try_from(delay).unwrap_or(0));
        }
        Some(late_s)
    }
}

/// Rounds a delay up to days.
pub(super) fn late_days(late_s: u64) -> u64 {
    late_s.div_ceil(DAY_S)
}
