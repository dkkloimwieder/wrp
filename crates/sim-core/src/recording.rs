//! Independent, deterministic limits for optional simulation recordings.
use crate::item_check::CheckSums;
use chrono::NaiveDate;

/// Remaining values and bytes of one recording in one case.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    values: usize,
    bytes: usize,
}
impl Budget {
    /// Divides both limits before any worker starts. Shared data uses one slot.
    #[must_use]
    pub fn new(values: usize, bytes: usize, slots: usize) -> Self {
        let slots = slots.max(1);
        Self {
            values: values / slots,
            bytes: bytes / slots,
        }
    }
    /// Reserves a batch or returns None. Discard the entire recording on failure.
    pub fn reserve(&mut self, values: usize, bytes: usize) -> Option<()> {
        let values = self.values.checked_sub(values)?;
        let bytes = self.bytes.checked_sub(bytes)?;
        *self = Self { values, bytes };
        Some(())
    }
}

/// Each case starts with the same independent allowances.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Allowances {
    shared_stops: Budget,
    pub(crate) releases: Budget,
}

impl Allowances {
    pub(crate) fn new(slots: usize) -> Self {
        Self {
            shared_stops: Budget::new(1_000_000, 128 << 20, slots),
            releases: Budget::new(4_000_000, 256 << 20, slots),
        }
    }
}

/// Optional rows of a finished case. None means that the recording was omitted.
#[derive(Debug, Default)]
pub struct Recordings {
    /// Counted releases and shipments in durable key order within each line.
    pub sales_releases: Option<Releases>,
    /// Open stop seconds after removing shared stops counted by an earlier center.
    /// Only weeks that differ from the ordinary center week need a row.
    pub shared_stops: Option<Vec<(usize, NaiveDate, Vec<i64>)>>,
}
impl Recordings {
    pub(crate) fn record(&mut self, checks: &CheckSums, allowances: Allowances) {
        self.shared_stops = shared_stops(checks, allowances.shared_stops);
    }
}

fn shared_stops(
    checks: &CheckSums,
    mut budget: Budget,
) -> Option<Vec<(usize, NaiveDate, Vec<i64>)>> {
    let mut rows = Vec::new();
    for (center, week, seconds) in checks.shared_stops() {
        let count = seconds.size_hint().1?;
        budget.reserve(count, 192usize.checked_add(count.checked_mul(8)?)?)?;
        rows.push((
            center,
            week,
            seconds.map(i64::try_from).collect::<Result<_, _>>().ok()?,
        ));
    }
    Some(rows)
}

use crate::{basis::CostBasis, calendar::SimClock, input::StartData, stats, world::Sale};
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};

/// A release and its two local day offsets for each trial.
#[derive(Debug)]
pub struct Release {
    /// Actual need date, also for a sale from the warm-up.
    pub need_date: NaiveDate,
    /// Full quantity in the base unit.
    pub quantity: Decimal,
    /// Day of shipment, absent outside counted time.
    pub shipment_days: Vec<Option<i16>>,
    /// First day no longer overdue. Zero for a warm-up release.
    pub overdue_until_days: Vec<i16>,
}

/// Historical dimensions for a line without a line result.
#[derive(Debug)]
pub struct Owner {
    /// Sales order.
    pub order: ExtKey,
    /// Customer of the order.
    pub customer: ExtKey,
    /// Item shipped.
    pub item: ExtKey,
    /// Shipping site.
    pub site: ExtKey,
    /// Estimated cost of one unit.
    pub cost: Option<Decimal>,
}

/// Release rows of one case.
#[derive(Debug)]
pub struct Releases {
    budget: Budget,
    /// Keyed by line and position in the world sorted by durable key.
    pub rows: BTreeMap<(ExtKey, usize), Release>,
    /// Only lines absent from the original results.
    pub owners: BTreeMap<ExtKey, Owner>,
}

impl Releases {
    pub(crate) fn new(budget: Budget) -> Self {
        Self {
            budget,
            rows: BTreeMap::new(),
            owners: BTreeMap::new(),
        }
    }

    pub(crate) fn add(
        &mut self,
        data: &StartData,
        basis: &CostBasis,
        clock: &SimClock,
        sales: &[Sale],
        open: &BTreeSet<usize>,
        trial: usize,
        lines: &[crate::charts::LineRow],
    ) -> Option<()> {
        let trials = usize::try_from(data.settings.trials).ok()?;
        let period = basis.period();
        let offset = |date: NaiveDate| i16::try_from((date - period.first_date()).num_days()).ok();
        for (position, sale) in sales.iter().enumerate() {
            let s = &sale.order;
            let due = period.contains_date(s.need_date);
            let shipment = match sale.shipped_at.filter(|at| period.contains_arrival(*at)) {
                Some(at) => Some(offset(clock.date_at(at).ok()?)?),
                None if due => None,
                None => continue,
            };
            let end = if !due {
                0
            } else if open.contains(&position) {
                offset(period.end_date())?
            } else {
                let date = stats::shipped_late_on(clock, s.need_date, sale.shipped_at?)
                    .ok()?
                    .unwrap_or(s.need_date);
                offset(date.max(s.need_date))?
            };
            // Reserve the full trial arrays when the first worker sees the release.
            let row = match self.rows.entry((s.line.clone(), position)) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    self.budget.reserve(
                        trials,
                        320usize
                            .checked_add(trials.checked_mul(6)?)?
                            .checked_add(s.line.0.len())?,
                    )?;
                    if lines
                        .binary_search_by(|l| l.sales_order_line_id.cmp(&s.line))
                        .is_err()
                        && !self.owners.contains_key(&s.line)
                    {
                        let owner = data.owners.get(&s.line)?;
                        let mut bytes = 512usize;
                        for key in [
                            &s.line,
                            &owner.sales_order_id,
                            &owner.customer_id,
                            &s.node.item_id,
                            &s.node.site_location_id,
                        ] {
                            bytes = bytes.checked_add(key.0.len())?;
                        }
                        self.budget.reserve(0, bytes)?;
                        self.owners.insert(
                            s.line.clone(),
                            Owner {
                                order: owner.sales_order_id.clone(),
                                customer: owner.customer_id.clone(),
                                item: s.node.item_id.clone(),
                                site: s.node.site_location_id.clone(),
                                cost: basis
                                    .position(&s.node)
                                    .ok()
                                    .map(|i| basis.places()[i].standard),
                            },
                        );
                    }
                    e.insert(Release {
                        need_date: s.need_date,
                        quantity: s.quantity,
                        shipment_days: vec![None; trials],
                        overdue_until_days: vec![0; trials],
                    })
                }
            };
            row.shipment_days[trial] = shipment;
            row.overdue_until_days[trial] = end;
        }
        Some(())
    }
}
