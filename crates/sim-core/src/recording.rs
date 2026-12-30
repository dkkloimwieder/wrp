//! Independent, deterministic limits for optional simulation recordings.
use crate::{basis::Period, calendar::SimClock, input::StartData, stats, world::Sale};
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};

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
    // Half for temporary order events across all concurrent trials, half for case rows.
    pub(crate) fn event_limit(self, trials: usize) -> usize {
        self.bytes / 2 / trials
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
    plans: Budget,
    supplies: Budget,
    pub(crate) orders: Budget,
    pub(crate) periods: Budget,
    reasons: Budget,
    pub(crate) centers: Budget,
    pub(crate) costs: Budget,
    scrap: Budget,
    pub(crate) purchases: Budget,
    pub(crate) shared_stops: Budget,
    pub(crate) releases: Budget,
}

impl Allowances {
    pub(crate) fn new(slots: usize) -> Self {
        Self {
            plans: Budget::new(52_000_000, 1664 << 20, slots),
            supplies: Budget::new(8_000_000, 2048 << 20, slots),
            orders: Budget::new(8_000_000, 2048 << 20, slots),
            periods: Budget::new(8_000_000, 512 << 20, slots),
            reasons: Budget::new(4_000_000, 256 << 20, slots),
            centers: Budget::new(40_000_000, 1280 << 20, slots),
            costs: Budget::new(300_000, 32 << 20, slots),
            scrap: Budget::new(300_000, 8 << 20, slots),
            purchases: Budget::new(4_000_000, 2048 << 20, slots),
            shared_stops: Budget::new(1_000_000, 128 << 20, slots),
            releases: Budget::new(4_000_000, 256 << 20, slots),
        }
    }
}

/// Optional rows of a finished case. None means that the recording was omitted.
#[derive(Debug, Default)]
pub struct Recordings {
    /// Changed and previous quantities by trial, then item-site and counted day.
    pub plans: Option<Vec<Vec<[Decimal; 2]>>>,
    /// Active supply dates in trial order.
    pub supplies: Option<Vec<SupplyTrial>>,
    /// Order activity by item, date and type.
    pub orders: Option<OrderDays>,
    /// Inclusive eligibility dates by trial.
    pub periods: Option<OrderPeriods>,
    /// Bookings by sales line, reason and trial.
    pub line_reasons: Option<LineReasons>,
    /// One vector per trial, then center and day.
    pub center_days: Option<Vec<Vec<CenterDay>>>,
    /// One vector per trial in site day row order.
    pub cost_days: Option<Vec<Vec<CostDay>>>,
    /// Value lost at operation end, in site day row order.
    pub scrap_days: Option<Vec<Vec<[Decimal; 1]>>>,
    /// Active vendor days with one entry per trial.
    pub purchases: Option<Purchases>,
    /// Counted releases and shipments in durable key order within each line.
    pub sales_releases: Option<Releases>,
    /// Open stop seconds after removing shared stops counted by an earlier center.
    /// Only weeks that differ from the ordinary center week need a row.
    pub shared_stops: Option<Vec<(usize, NaiveDate, Vec<i64>)>>,
}
impl Recordings {
    pub(crate) fn record(&mut self, checks: &mut CheckSums) {
        if let Some(reasons) = &mut self.line_reasons {
            reasons
                .rows
                .sort_unstable_by_key(|&(line, reason, trial, _)| (trial, line, reason));
        }
        self.shared_stops = checks.shared_stops();
    }
}

/// Active supplies by item position, local day and order type.
#[derive(Debug, Default)]
pub struct SupplyTrial {
    /// Quantities and unrounded amounts before pooling.
    pub rows: BTreeMap<(usize, NaiveDate, &'static str), SupplyDay>,
    budget: Option<Budget>,
}

/// Supply totals of one trial.
#[derive(Debug, Default)]
pub struct SupplyDay {
    /// Good output or arrivals.
    pub quantity: Decimal,
    /// The five differences with parts at estimated prices.
    pub difference: Decimal,
    /// Actual cost including the carried cost of parts.
    pub actual: Decimal,
}

impl SupplyTrial {
    pub(crate) fn book(
        &mut self,
        key: (usize, NaiveDate, &'static str),
        totals: &crate::ledger::ItemTotals,
    ) -> Option<()> {
        if !self.rows.contains_key(&key) {
            self.budget.as_mut()?.reserve(1, 256)?;
        }
        let row = self.rows.entry(key).or_default();
        let c = &totals.causes;
        row.quantity = row.quantity.checked_add(totals.units)?;
        row.actual = row.actual.checked_add(totals.total_cost)?;
        for v in [c.lot_size, c.run_time, c.material, c.scrap, c.source] {
            row.difference = row.difference.checked_add(v)?;
        }
        Some(())
    }
}
impl Recordings {
    pub(crate) fn start_items(
        &mut self,
        limits: Allowances,
        trials: usize,
        items: usize,
        days: usize,
    ) {
        if days == 0 {
            return;
        }
        let mut budget = limits.plans;
        self.plans = items
            .checked_mul(days)
            .and_then(|n| n.checked_mul(trials))
            .and_then(|n| {
                budget.reserve(n, n.checked_mul(32)?.checked_add(trials.checked_mul(24)?)?)
            })
            .map(|()| vec![Vec::new(); trials]);
        let mut b = limits.supplies;
        // Reserve the trial maps even when there are no supplies.
        if trials
            .checked_mul(size_of::<SupplyTrial>())
            .and_then(|bytes| b.reserve(0, bytes))
            .is_none()
        {
            self.supplies = None;
            return;
        }
        let budget = Budget::new(b.values, b.bytes, trials);
        self.supplies = Some(
            (0..trials)
                .map(|_| SupplyTrial {
                    budget: Some(budget),
                    ..Default::default()
                })
                .collect(),
        );
    }
}

/// Activity of one trial on an active day.
#[derive(Debug, Default, Clone, Copy)]
pub struct OrderDay {
    /// Orders made real.
    pub orders: i32,
    /// Original units.
    pub quantity: Decimal,
    /// Setup at operation start.
    pub setup_s: i64,
    /// Setup at the operation rate.
    pub setup_cost: Decimal,
    /// First reductions.
    pub reduced: i32,
}

/// Sparse activity with dense trial arrays.
#[derive(Debug)]
pub struct OrderDays {
    budget: Budget,
    trials: usize,
    /// Position in item stock, date and order type.
    pub rows: BTreeMap<(usize, NaiveDate, &'static str), Vec<OrderDay>>,
}
impl OrderDays {
    pub(crate) fn day(
        &mut self,
        trial: usize,
        place: usize,
        date: NaiveDate,
        ty: &'static str,
    ) -> Option<&mut OrderDay> {
        use std::collections::btree_map::Entry;
        let row = match self.rows.entry((place, date, ty)) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                self.budget.reserve(
                    self.trials,
                    192usize.checked_add(self.trials.checked_mul(64)?)?,
                )?;
                e.insert(vec![OrderDay::default(); self.trials])
            }
        };
        Some(&mut row[trial])
    }
}

/// One entry for each eligible job or transfer.
#[derive(Debug)]
pub struct OrderPeriods {
    pub(crate) budget: Budget,
    /// Trials in order, then item stock position, type and inclusive dates.
    pub rows: Vec<Vec<(usize, &'static str, NaiveDate, NaiveDate)>>,
}

/// Positive contributions in millionths of a day.
#[derive(Debug)]
pub struct LineReasons {
    budget: Budget,
    /// Line position, reason, one-based trial and booked amount. Finished cases sort by trial, line and reason.
    pub rows: Vec<(usize, crate::late_days::LateReason, u32, u64)>,
}

impl LineReasons {
    pub(crate) fn add(
        &mut self,
        trial: u32,
        lines: &[crate::charts::LineRow],
        late: &[crate::late_days::LateLine],
    ) -> Option<()> {
        for line in late {
            let i = lines
                .binary_search_by(|l| l.sales_order_line_id.cmp(&line.line))
                .ok()?;
            let mut totals = BTreeMap::<_, u64>::new();
            for (key, days) in line.booked() {
                let sum = totals.entry(key.reason).or_default();
                *sum = sum.checked_add(days)?;
            }
            self.budget
                .reserve(totals.len(), totals.len().checked_mul(64)?)?;
            self.rows.extend(
                totals
                    .into_iter()
                    .map(|(reason, days)| (i, reason, trial, days)),
            );
        }
        Some(())
    }
}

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
        start: &crate::input::CaseStart,
        sales: &[Sale],
        open: &BTreeSet<usize>,
        trial: usize,
        lines: &[crate::charts::LineRow],
    ) -> Option<()> {
        let basis = data.basis_of(start);
        let clock = &data.factory_of(start).clock;
        let trials = usize::try_from(data.settings.trials).ok()?;
        let period = basis.period();
        for (position, sale) in sales.iter().enumerate() {
            let s = &sale.order;
            let (shipment, end) = offsets(period, clock, sale, open.contains(&position))?;
            if shipment.is_none() && !period.contains_date(s.need_date) {
                continue;
            }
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

// The shipment belongs to its local date. The closing balance uses the last
// second before shipment, unless the books had already closed.
fn offsets(
    period: Period,
    clock: &SimClock,
    sale: &Sale,
    open_at_end: bool,
) -> Option<(Option<i16>, i16)> {
    let offset = |date: NaiveDate| i16::try_from((date - period.first_date()).num_days()).ok();
    let shipment = match sale.shipped_at.filter(|at| period.contains_arrival(*at)) {
        Some(at) => Some(offset(clock.date_at(at).ok()?)?),
        None => None,
    };
    let need = sale.order.need_date;
    let end = if !period.contains_date(need) {
        0
    } else if open_at_end {
        offset(period.end_date())?
    } else {
        let date = stats::shipped_late_on(clock, need, sale.shipped_at?)
            .ok()?
            .unwrap_or(need);
        offset(date.max(need))?
    };
    Some((shipment, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{clock, midnight, node, sale, settings};

    #[test]
    fn bookings_combine_two_centers_on_one_line() {
        use crate::charts::{LineRow, SalesLineOwner};
        use crate::late_days::{LateLine, LateReason, LateRest, ReasonDays};
        let id = ExtKey("sale".into());
        let row = LineRow {
            policy_number: 1,
            condition_number: 1,
            sales_order_line_id: id.clone(),
            owner: SalesLineOwner {
                sales_order_id: id.clone(),
                customer_id: id.clone(),
                numbers: None,
            },
            item_id: id.clone(),
            site_location_id: id.clone(),
            need_date: crate::fixture::date(0),
            quantity: 1.into(),
            standard_cost: None,
            results: vec![],
        };
        let rest = |center: &str, micros| LateRest {
            days: ReasonDays {
                reason: LateReason::NoFreeHours,
                micros,
            },
            node: None,
            work_center_id: Some(ExtKey(center.into())),
        };
        let line = LateLine {
            line: id,
            late_days: 4,
            shipped_at: None,
            steps: vec![],
            rest: vec![
                rest("a", 1_000_000),
                rest("b", 2_000_000),
                LateRest {
                    days: ReasonDays {
                        reason: LateReason::StartedTooLate,
                        micros: 1_000_000,
                    },
                    node: Some(node("gear", "west").into()),
                    work_center_id: None,
                },
            ],
        };
        let finish = |trials: [u32; 2]| {
            let mut result = Recordings::default();
            let limits = Allowances::new(1);
            result.start(limits, 2, 0, None);
            for trial in trials {
                let added = result.line_reasons.as_mut().and_then(|r| {
                    r.add(
                        trial,
                        std::slice::from_ref(&row),
                        std::slice::from_ref(&line),
                    )
                });
                assert_eq!(added, Some(()));
            }
            result.record(&mut CheckSums::default());
            result.line_reasons.map(|r| r.rows)
        };
        assert_eq!(finish([2, 1]), finish([1, 2]));
        let mut facts = LineReasons {
            budget: Budget::new(2, 128, 1),
            rows: Vec::new(),
        };
        assert_eq!(facts.add(2, &[row], &[line]), Some(()));
        assert_eq!(
            facts.rows,
            [
                (0, LateReason::NoFreeHours, 2, 3_000_000),
                (0, LateReason::StartedTooLate, 2, 1_000_000)
            ]
        );
    }

    #[test]
    fn plans_and_supplies_have_independent_limits() -> Result<(), &'static str> {
        let mut limits = Allowances::new(5);
        let mut facts = Recordings::default();
        limits.plans = Budget::new(3, 1024, 1);
        facts.start_items(limits, 2, 1, 2);
        assert!(facts.plans.is_none());
        let key = (0, crate::fixture::date(1), "make");
        let row = crate::ledger::ItemTotals::default();
        assert!(
            facts.supplies.as_mut().ok_or("missing supply recorder")?[0]
                .book(key, &row)
                .is_some()
        );
        limits.plans = Budget::new(4, 1024, 1);
        limits.supplies = Budget::new(1, 1024, 1);
        facts.start_items(limits, 2, 1, 2);
        assert!(
            facts.supplies.as_mut().ok_or("missing supply recorder")?[0]
                .book(key, &row)
                .is_none()
        );
        assert!(facts.plans.is_some());
        Ok(())
    }

    #[test]
    fn empty_sites_and_omitted_sites_are_different() {
        for sites in [Some(0), None] {
            let mut facts = Recordings::default();
            facts.start(Allowances::new(1), 2, 0, sites);
            assert_eq!(facts.cost_days.is_some(), sites.is_some());
            assert_eq!(facts.scrap_days.is_some(), sites.is_some());
        }
    }

    #[test]
    fn daily_limits_do_not_borrow_from_other_recordings() {
        let mut limits = Allowances::new(2);
        limits.scrap = Budget::new(1, 1024, 1);
        limits.centers = Budget::new(10, 1, 1);
        limits.purchases = Budget::new(2, 2048, 1);
        let mut facts = Recordings::default();
        facts.start(limits, 2, 1, Some(1));
        assert!(facts.center_days.is_none() && facts.scrap_days.is_none());
        assert!(facts.cost_days.is_some());
        // Two trials with different vendor days need four stored values.
        for trial in [1, 0] {
            let mut rows = Some(limits.purchase_trial(2));
            PurchaseTrial::change(&mut rows, trial, crate::fixture::date(0), |_| Some(()));
            facts.add_purchases(trial, 2, rows);
        }
        assert!(facts.purchases.is_none());
        assert!(facts.cost_days.is_some());
    }

    #[test]
    fn midnight_has_two_dates_and_extra_days_keep_the_close() -> Result<(), crate::SimError> {
        let clock = clock(8, &[]);
        let mut run = settings(4, &["base"]);
        run.warm_up_days = 1;
        let period = Period::new(&clock, &run)?;
        let mut row = Sale {
            order: sale("one", &node("gear", "west"), 1, 1),
            shipped_at: Some(midnight(3)),
        };
        assert_eq!(offsets(period, &clock, &row, false), Some((Some(2), 1)));
        row.shipped_at = Some(midnight(2));
        assert_eq!(offsets(period, &clock, &row, false), Some((Some(1), 0)));
        for day in [5, 6] {
            row.shipped_at = Some(midnight(day));
            assert_eq!(offsets(period, &clock, &row, true), Some((None, 4)));
        }
        row.order.need_date = crate::fixture::date(0);
        row.shipped_at = Some(midnight(1));
        assert_eq!(offsets(period, &clock, &row, false), Some((Some(0), 0)));
        Ok(())
    }
}

/// Seconds by work center on a local day.
#[derive(Debug, Default, Clone, Copy)]
pub struct CenterDay {
    /// Open time without work or a stop.
    pub gap: u64,
    /// Sum of ready operation waits.
    pub waiting: u64,
    /// Stops during open time.
    pub stopped: u64,
    /// Open stops assigned to the first center.
    pub stopped_once: u64,
}

/// Lot size, run time, material, source and job loss.
pub type CostDay = [Decimal; 5];

/// Counts and money by vendor and local day.
#[derive(Debug, Default, Clone, Copy)]
pub struct PurchaseDay {
    /// Uses the same event amounts as the vendor total.
    pub values: crate::charts::VendorValues,
    /// Longest positive delay on this promised date.
    pub highest: Option<i16>,
}

/// Sparse vendor days in a case.
#[derive(Debug)]
pub struct Purchases {
    /// Vendor position and date, then trial.
    pub rows: BTreeMap<(usize, NaiveDate), Vec<PurchaseDay>>,
    budget: Budget,
}

#[derive(Debug)]
pub(crate) struct PurchaseTrial {
    pub(crate) rows: BTreeMap<(usize, NaiveDate), PurchaseDay>,
    budget: Budget,
}
impl PurchaseTrial {
    pub(crate) fn change(
        slot: &mut Option<Self>,
        vendor: usize,
        day: NaiveDate,
        add: impl FnOnce(&mut PurchaseDay) -> Option<()>,
    ) {
        let Some(rows) = slot else { return };
        let key = (vendor, day);
        if (!rows.rows.contains_key(&key) && rows.budget.reserve(1, 256).is_none())
            || add(rows.rows.entry(key).or_default()).is_none()
        {
            *slot = None;
        }
    }
}

impl Allowances {
    pub(crate) fn purchase_trial(self, trials: usize) -> PurchaseTrial {
        let mut budget = self.purchases;
        budget.values /= trials;
        budget.bytes = budget.bytes / 2 / trials;
        PurchaseTrial {
            rows: BTreeMap::new(),
            budget,
        }
    }
}

impl Recordings {
    pub(crate) fn start(
        &mut self,
        limits: Allowances,
        trials: usize,
        centers: usize,
        sites: Option<usize>,
    ) {
        fn fits(mut budget: Budget, trials: usize, n: usize, width: usize) -> Option<()> {
            let count = n.checked_mul(trials)?;
            budget.reserve(
                count,
                count
                    .checked_mul(width)?
                    .checked_add(trials.checked_mul(24)?)?,
            )
        }
        self.center_days =
            fits(limits.centers, trials, centers, 32).map(|()| vec![Vec::new(); trials]);
        if let Some(sites) = sites {
            self.scrap_days =
                fits(limits.scrap, trials, sites, 16).map(|()| vec![Vec::new(); trials]);
            self.cost_days =
                fits(limits.costs, trials, sites, 80).map(|()| vec![Vec::new(); trials]);
        }
        let mut budget = limits.orders;
        budget.bytes /= 2;
        self.orders = Some(OrderDays {
            budget,
            rows: BTreeMap::new(),
            trials,
        });
        let mut budget = limits.periods;
        budget.bytes /= 2;
        self.periods = trials
            .checked_mul(24)
            .and_then(|bytes| budget.reserve(0, bytes))
            .map(|()| OrderPeriods {
                budget,
                rows: vec![Vec::new(); trials],
            });
        self.line_reasons = Some(LineReasons {
            budget: limits.reasons,
            rows: Vec::new(),
        });
        let mut budget = limits.purchases;
        budget.bytes /= 2;
        self.purchases = Some(Purchases {
            rows: BTreeMap::new(),
            budget,
        });
    }

    pub(crate) fn add_purchases(
        &mut self,
        trial: usize,
        trials: usize,
        rows: Option<PurchaseTrial>,
    ) {
        let Some(out) = &mut self.purchases else {
            return;
        };
        let Some(rows) = rows else {
            self.purchases = None;
            return;
        };
        for (key, day) in rows.rows {
            if !out.rows.contains_key(&key)
                && trials
                    .checked_mul(80)
                    .and_then(|n| n.checked_add(128))
                    .and_then(|bytes| out.budget.reserve(trials, bytes))
                    .is_none()
            {
                self.purchases = None;
                return;
            }
            out.rows
                .entry(key)
                .or_insert_with(|| vec![PurchaseDay::default(); trials])[trial] = day;
        }
    }
}
