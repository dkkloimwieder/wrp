//! Hand cases for available and capable to promise.
#![expect(clippy::unwrap_used, reason = "the hand cases have valid inputs")]

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::promise::{Options, Reason, atp, ctp};
use mrp_core::{
    CapacityDay, CapacityInput, CapacityOperation, DemandRef, ExpiringStock, ExtKey,
    PlanningSnapshot, PoolNodeKey, StoredOperation, WorkCenterCapacity, plan,
};
use rust_decimal::Decimal;
use std::collections::BTreeSet;

fn ungrouped(b: SnapshotBuilder) -> PlanningSnapshot {
    let mut s = b.build();
    for policy in &mut s.policies {
        policy.combine_days = 0;
    }
    s
}

fn buy(lead: u32, stock: i32) -> (SnapshotBuilder, PoolNodeKey) {
    let mut b = SnapshotBuilder::default();
    let n = b.item("bolt");
    b.buy(&n, lead);
    if stock > 0 {
        b.free_stock(&n, stock);
    }
    (b, n)
}

fn available(s: &PlanningSnapshot, n: &PoolNodeKey, planned: bool, changes: &[(i32, i32)]) {
    let rows = atp(
        s,
        n,
        Options {
            count_planned_orders: planned,
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(rows.len(), 91);
    for i in 0..=90 {
        let expected = changes.iter().rev().find(|(d, _)| *d <= i).unwrap().1;
        assert_eq!(rows[&day(i)], Decimal::from(expected), "D{i}");
    }
}

fn purchases(safety: i32) -> (PlanningSnapshot, PoolNodeKey) {
    let (mut b, n) = buy(2, 10);
    b.po(&n, 20, 5);
    b.po(&n, 10, 12);
    b.sale(&n, 8, 2);
    b.sale(&n, 15, 8);
    let mut s = ungrouped(b);
    s.policies[0].safety_stock_qty = safety.into();
    (s, n)
}
#[test]
fn atp_a() {
    let (s, n) = purchases(0);
    available(&s, &n, false, &[(0, 2), (5, 7), (12, 17)]);
}
#[test]
fn atp_b() {
    let (s, n) = purchases(3);
    available(&s, &n, false, &[(0, 0), (5, 4), (12, 14)]);
}
#[test]
fn atp_c() {
    let (mut b, n) = buy(2, 5);
    b.sale(&n, 8, 4);
    b.po(&n, 10, 6);
    available(&ungrouped(b), &n, false, &[(0, 0), (6, 7)]);
}
#[test]
fn atp_d() {
    let (mut b, n) = buy(2, 0);
    b.sale(&n, 5, 10);
    let mut s = ungrouped(b);
    s.sources[0].min_order_qty = 8.into();
    available(&s, &n, false, &[(0, 0)]);
    available(&s, &n, true, &[(0, 0), (10, 3)]);
}
#[test]
fn atp_e() {
    let (mut b, n) = buy(2, 10);
    b.forecast(&n, 10, 5);
    available(&ungrouped(b), &n, false, &[(0, 10)]);
}
#[test]
fn atp_f() {
    let (mut b, n) = buy(2, 10 - 4);
    let stock = b.hard_inventory(&n, 4);
    let sale = b.sale(&n, 4, 9);
    b.hard_allocation(&stock, &sale, 4);
    available(&ungrouped(b), &n, false, &[(0, 6)]);
}
#[test]
fn atp_g() {
    let (mut b, n) = buy(3, 30);
    let gear = b.item("gear");
    let rev = b.bom(&gear);
    b.component(&rev, &n, 2);
    b.make(&gear, &rev, 1);
    let job = b.work_order(&gear, 6, 3, 5, Some(2));
    b.work_order_input(&job, &n, 12, 3);
    available(&ungrouped(b), &n, false, &[(0, 18)]);
}
#[test]
fn atp_h() {
    let (mut b, n) = buy(2, 0);
    b.po(&n, 5, -2);
    available(&ungrouped(b), &n, false, &[(0, 5)]);
}
#[test]
fn atp_i() {
    let (mut b, n) = buy(2, 5);
    b.sale(&n, 8, 4);
    let mut s = ungrouped(b);
    s.opening_stock[0].expiring.insert(
        ExtKey("lot".into()),
        ExpiringStock {
            last_usable_date: day(6),
            free_qty: 10.into(),
        },
    );
    available(&s, &n, false, &[(0, 7), (7, 5)]);
}

struct Case {
    s: PlanningSnapshot,
    n: PoolNodeKey,
    firm: BTreeSet<DemandRef>,
    options: Options,
}
fn case(b: SnapshotBuilder, n: PoolNodeKey) -> Case {
    let mut s = ungrouped(b);
    s.capacity = Some(CapacityInput::default());
    Case {
        s,
        n,
        firm: BTreeSet::new(),
        options: Options::default(),
    }
}
fn bought(lead: u32, stock: i32) -> Case {
    let (b, n) = buy(lead, stock);
    case(b, n)
}

fn gears(
    stock: i32,
    bolts: i32,
    target: i64,
    bookings: &[(i32, i64)],
    east: bool,
    firm: bool,
) -> Case {
    let (mut b, bolt) = buy(3, bolts);
    let gear = b.item("gear");
    let rev = b.bom(&gear);
    b.component(&rev, &bolt, 2);
    b.make(&gear, &rev, 1);
    if stock > 0 {
        b.free_stock(&gear, stock);
    }
    let old = firm.then(|| b.sale(&gear, 4, 3));
    let sold = if east {
        let cal = b.calendar(127);
        let site = b.site(&cal);
        let n = b.item_at("gear", &site);
        b.transfer(&n, &gear.site_location_id, 4);
        n
    } else {
        gear
    };
    let mut c = case(b, sold);
    c.firm.extend(old);
    let make = &mut c.s.sources[1];
    make.lead_time_fixed_days = Some(Decimal::ZERO);
    make.lead_time_per_unit_days = Some(Decimal::from(2) / Decimal::from(8));
    let cap = c.s.capacity.as_mut().unwrap();
    let press = ExtKey("press".into());
    cap.work_centers.insert(
        press.clone(),
        WorkCenterCapacity {
            number: "press".into(),
            unlimited: false,
            weekly: [CapacityDay {
                station_s: 8 * 3600,
                bucket_s: 8 * 3600 * target / 100,
            }; 7],
            dates: Default::default(),
        },
    );
    cap.routes.insert(
        rev,
        vec![CapacityOperation {
            bom_operation_id: ExtKey("form".into()),
            work_center_id: press.clone(),
            setup_s: Decimal::ZERO,
            run_rate: Decimal::ONE / Decimal::from(2),
        }],
    );
    for &(d, h) in bookings {
        cap.stored_operations.push(StoredOperation {
            work_center_id: press.clone(),
            days: [(day(d), h * 3600)].into(),
        });
    }
    c
}
fn gear() -> Case {
    gears(0, 100, 100, &[], false, false)
}

impl Case {
    fn lines(&self, qty: i32, d: i32, count: usize) -> Vec<mrp_core::DemandOccurrence> {
        let mut b = SnapshotBuilder::default();
        for _ in 0..count {
            b.sale(&self.n, qty, d);
        }
        let mut lines = b.build().demands;
        for (i, line) in lines.iter_mut().enumerate() {
            line.durable_key = format!("new{i}");
            line.demand = DemandRef::SalesOrderLine(ExtKey(line.durable_key.clone()));
        }
        lines
    }
    fn check(&self, qty: i32, d: i32, expected: &[Result<i32, Reason>], free: Option<i32>) {
        let lines = self.lines(qty, d, expected.len());
        {
            let result = ctp(&self.s, &lines, &self.firm, self.options).unwrap();
            assert_eq!(result.lines.len(), expected.len());
            let mut s = self.s.clone();
            for ((answer, line), want) in result.lines.iter().zip(&lines).zip(expected) {
                assert_eq!(answer.date, want.clone().map(day));
                if let Some(q) = free {
                    assert_eq!(answer.atp, Some(q.into()));
                }
                if let Ok(date) = answer.date {
                    let mut sale = line.clone();
                    sale.need_date = date;
                    s.demands.push(sale);
                    let result = plan(&s).unwrap();
                    if self.n.item_id.0 == "gear" && qty == 6 && d == 2 {
                        assert!(result.planned_orders.is_empty());
                    }
                    for id in &self.firm {
                        let r = result.requirement(id).unwrap();
                        let limit = if r.need_date == day(10) {
                            day(30)
                        } else {
                            r.need_date
                        };
                        assert!(r.projected_coverage_date.is_some_and(|date| date <= limit));
                    }
                }
            }
        }
    }
    fn date(&self, q: i32, d: i32, want: i32) {
        self.check(q, d, &[Ok(want)], None);
    }
}
#[test]
fn ctp_a() {
    gears(10, 100, 100, &[], false, false).date(6, 2, 2);
}
#[test]
fn ctp_b() {
    gear().date(4, 0, 1);
}
#[test]
fn ctp_c() {
    gear().date(6, 0, 2);
}
#[test]
fn ctp_d_full() {
    gears(0, 100, 100, &[(0, 8)], false, false).date(4, 0, 2);
}
#[test]
fn ctp_d_part() {
    gears(0, 100, 100, &[(0, 5)], false, false).date(4, 0, 2);
}
#[test]
fn ctp_e() {
    gears(0, 100, 50, &[], false, false).date(4, 0, 2);
}
#[test]
fn ctp_f() {
    gears(4, 6, 100, &[], false, false).check(10, 0, &[Ok(5)], Some(4));
}
#[test]
fn ctp_g() {
    gears(4, 6, 100, &[(3, 8), (4, 8)], false, false).date(10, 0, 7);
}
#[test]
fn ctp_h() {
    gears(4, 6, 100, &[], false, false).date(10, 10, 10);
}
#[test]
fn ctp_i() {
    bought(3, 0).date(10, 0, 3);
}
#[test]
fn ctp_j() {
    gears(0, 100, 100, &[], true, false).date(4, 0, 5);
}
#[test]
fn ctp_k() {
    gears(0, 100, 100, &[], false, true).date(12, 3, 4);
}

fn old(lead: u32, stock: i32, d: i32, firm: bool) -> Case {
    let (mut b, n) = buy(lead, stock);
    let sale = b.sale(&n, 10, d);
    let mut c = case(b, n);
    if firm {
        c.firm.insert(sale);
    }
    c
}
#[test]
fn ctp_l_firm() {
    old(30, 10, 20, true).date(10, 5, 30);
}
#[test]
fn ctp_l_flexible() {
    old(30, 10, 20, false).date(10, 5, 5);
}
#[test]
fn ctp_m() {
    old(10, 10, 20, true).date(10, 5, 5);
}
#[test]
fn ctp_n() {
    old(30, 0, 10, true).date(5, 10, 30);
}
#[test]
fn ctp_o() {
    let mut c = bought(2, 3);
    c.s.policies[0].safety_stock_qty = 3.into();
    c.date(3, 0, 2);
    c.options.promise_safety_stock = true;
    c.date(3, 0, 0);
}
#[test]
fn ctp_p() {
    bought(5, 10).check(10, 1, &[Ok(1), Ok(5)], None);
}
#[test]
fn ctp_q() {
    let mut c = bought(30, 0);
    c.s.display_horizon_date = day(20);
    c.s.calc_horizon_date = day(20);
    c.check(10, 0, &[Err(Reason::Horizon)], None);
}
#[test]
fn ctp_r_stock() {
    let mut c = gears(4, 100, 100, &[], false, false);
    c.s.capacity.as_mut().unwrap().routes.clear();
    c.date(4, 2, 2);
}
#[test]
fn ctp_r_route() {
    let mut c = gear();
    c.s.capacity.as_mut().unwrap().routes.clear();
    c.check(
        4,
        2,
        &[Err(Reason::Unrated {
            item: c.n.item_id.clone(),
            revision: c.s.boms[0].id.clone(),
        })],
        None,
    );
}
#[test]
fn ctp_r_capacity() {
    let mut c = gear();
    c.s.capacity = None;
    {
        assert!(ctp(&c.s, &c.lines(4, 2, 1), &c.firm, c.options).is_err());
    }
}

#[test]
fn atp_j() {
    let mut c = gears(0, 0, 100, &[], false, false);
    let mut b = SnapshotBuilder::default();
    let bolt = b.item("bolt");
    let job = b.work_order(&c.n, 5, 2, 4, Some(2));
    b.work_order_input(&job, &bolt, 10, 2);
    b.po(&bolt, 10, 7);
    let extra = b.build();
    c.s.demands = extra.demands;
    c.s.supplies = extra.supplies;
    available(&c.s, &c.n, false, &[(0, 0), (9, 5)]);
}
#[test]
fn atp_k() {
    let (mut b, n) = buy(3, 10);
    b.sale(&n, 6, 40);
    let mut s = ungrouped(b);
    s.display_horizon_date = day(30);
    s.calc_horizon_date = day(30);
    let free = atp(&s, &n, Options::default()).unwrap();
    for d in 0..=30 {
        assert_eq!(free[&day(d)], Decimal::from(4));
    }
}
#[test]
fn atp_l() {
    let (mut b, mut n) = buy(3, 0);
    n.demand_pool_id = ExtKey("project".into());
    b.free_stock(&n, 5);
    let mut s = ungrouped(b);
    s.policies[0].safety_stock_qty = 3.into();
    s.policies[0].pool_isolated = true;
    available(&s, &n, false, &[(0, 5)]);
}
fn prior(c: &mut Case, qty: i32, d: i32) -> DemandRef {
    let mut b = SnapshotBuilder::default();
    let id = b.sale(&c.n, qty, d);
    c.s.demands.extend(b.build().demands);
    id
}
#[test]
fn ctp_s() {
    let mut c = gears(10, 100, 100, &[], false, false);
    let id = prior(&mut c, 4, 181);
    c.firm.insert(id);
    let result = ctp(&c.s, &c.lines(6, 2, 1), &c.firm, c.options).unwrap();
    assert_eq!(result.lines[0].date, Ok(day(2)));
    assert_eq!(result.skipped_firm, 1);
}
#[test]
fn ctp_t() {
    let mut c = gear();
    c.s.capacity.as_mut().unwrap().routes.clear();
    prior(&mut c, 4, 10);
    c.check(
        4,
        20,
        &[Err(Reason::Unrated {
            item: c.n.item_id.clone(),
            revision: c.s.boms[0].id.clone(),
        })],
        None,
    );
}
#[test]
fn ctp_u() {
    let (mut b, bolt) = buy(3, 0);
    let gear = b.item("gear");
    b.free_stock(&gear, 1);
    let gear_rev = b.bom(&gear);
    b.component(&gear_rev, &bolt, 2);
    b.make(&gear, &gear_rev, 1);
    let kit = b.item("kit");
    let rev = b.bom(&kit);
    b.component(&rev, &bolt, 1);
    b.component(&rev, &gear, 1);
    b.make(&kit, &rev, 0);
    let mut c = case(b, kit);
    c.s.policies[2].phantom = true;
    c.s.capacity = gears(1, 0, 100, &[], false, false).s.capacity;
    c.date(1, 0, 3);
}
#[test]
fn ctp_v() {
    let mut c = gears(0, 0, 100, &[], false, false);
    let src = &mut c.s.sources[1];
    src.min_order_qty = 10.into();
    src.lead_time_days = 2;
    src.lead_time_fixed_days = None;
    src.lead_time_per_unit_days = None;
    prior(&mut c, 4, 1);
    c.date(6, 20, 20);
    c.s.demands.extend(c.lines(6, 20, 1));
    let p = plan(&c.s).unwrap();
    let jobs: Vec<_> = p.planned_orders.iter().filter(|o| o.node == c.n).collect();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].quantity, Decimal::from(10));
}

// Regression checks separate from the hand cases.
mod review {
    use super::*;
    use mrp_core::{MrpDates, OrderType};

    fn kit(b: &mut SnapshotBuilder, bolt: &PoolNodeKey) -> PoolNodeKey {
        let kit = b.item("kit");
        let rev = b.bom(&kit);
        b.component(&rev, bolt, 1);
        b.make(&kit, &rev, 0);
        kit
    }

    #[test]
    fn kit_sale_after_horizon() {
        let (mut b, bolt) = buy(3, 10);
        let kit = kit(&mut b, &bolt);
        b.sale(&kit, 6, 40);
        let mut s = b.build();
        s.policies[1].phantom = true;
        s.calc_horizon_date = day(30);
        s.display_horizon_date = day(30);
        assert_eq!(
            atp(&s, &bolt, Options::default()).unwrap()[&day(0)],
            Decimal::from(4)
        );

        // A receipt before the sale can cover the distant need.
        let mut b = SnapshotBuilder::default();
        b.po(&bolt, 6, 35);
        s.supplies = b.build().supplies;
        assert_eq!(
            atp(&s, &bolt, Options::default()).unwrap()[&day(0)],
            Decimal::TEN
        );
    }

    #[test]
    fn scheduled_job_needs_kit_before_purchase() {
        let (mut b, bolt) = buy(3, 5);
        let kit = kit(&mut b, &bolt);
        let gear = b.item("gear");
        let rev = b.bom(&gear);
        b.component(&rev, &kit, 1);
        b.make(&gear, &rev, 1);
        let job = b.work_order(&gear, 5, 2, 7, Some(2));
        b.work_order_input(&job, &kit, 5, 2);
        b.po(&bolt, 5, 4);
        let mut s = b.build();
        s.policies[1].phantom = true;
        s.supplies[0].mrp_dates = Some(MrpDates {
            start: day(5),
            due: day(7),
        });
        assert_eq!(
            atp(&s, &bolt, Options::default()).unwrap()[&day(0)],
            Decimal::ZERO
        );
    }

    #[test]
    fn open_job_uses_only_the_parts_of_an_expanded_kit() {
        for (stock, expected) in [(1, 4), (0, 9)] {
            let (mut b, bolt) = buy(3, stock);
            let kit = kit(&mut b, &bolt);
            let gear = b.item("gear");
            let revision = b.bom(&gear);
            b.component(&revision, &kit, 1);
            b.make(&gear, &revision, 2);
            let job = b.work_order(&gear, 5, 2, 4, Some(2));
            let input = b.work_order_input(&job, &kit, 1, 2);
            if stock == 0 {
                b.po(&bolt, 1, 7);
            }
            let other = b.item("other");
            b.buy(&other, 3);
            b.po(&other, 1, 7);
            b.sale(&other, 1, 7);
            let mut unpegged = b.build();
            unpegged.policies[1].phantom = true;
            unpegged.demands[1].parent = Some(input.clone());
            let original = plan(&unpegged).unwrap();
            assert!(original.peggings.iter().all(|peg| peg.supply != job));
            assert_eq!(
                original
                    .requirements_for_demand(&input)
                    .find(|r| r.node == kit)
                    .unwrap()
                    .projected_coverage_date,
                Some(day(7))
            );

            // A sale of one gear exposes the job's projected date on a normal peg.
            let mut pegged = unpegged.clone();
            let mut sales = SnapshotBuilder::default();
            sales.sale(&gear, 1, 12);
            pegged.demands.extend(sales.build().demands);
            let normal = plan(&pegged).unwrap();
            let arrival = normal
                .peggings
                .iter()
                .find(|peg| peg.supply == job)
                .unwrap()
                .effective_avail_date
                .unwrap();
            assert_eq!(arrival, day(expected));
            for (snapshot, units) in [(&unpegged, 5), (&pegged, 4)] {
                let free = atp(snapshot, &gear, Options::default()).unwrap();
                assert_eq!(
                    free.iter()
                        .find(|(_, qty)| **qty > Decimal::ZERO)
                        .map(|(&date, _)| date),
                    Some(arrival)
                );
                assert_eq!(free[&arrival], Decimal::from(units));
            }
        }
    }

    #[test]
    fn new_sale_with_firm_kit_parent_is_not_a_part() {
        let (mut b, bolt) = buy(3, 1);
        let kit = kit(&mut b, &bolt);
        let firm = b.sale(&kit, 1, 2);
        let other = b.item("other");
        b.buy(&other, 7);
        b.po(&other, 1, 7);
        let mut c = case(b, other);
        c.s.policies[1].phantom = true;
        c.firm.insert(firm.clone());
        let mut lines = c.lines(1, 7, 1);
        lines[0].parent = Some(firm.clone());
        let answer = ctp(&c.s, &lines, &c.firm, c.options).unwrap();
        assert_eq!(answer.lines[0].date, Ok(day(7)));

        c.s.demands.extend(lines);
        let result = plan(&c.s).unwrap();
        let part = result
            .requirements_for_demand(&firm)
            .find(|r| r.node == bolt)
            .unwrap();
        assert_eq!(part.projected_coverage_date, Some(day(0)));
    }

    #[test]
    fn empty_firm_kit_is_ready_today() {
        let (mut b, other) = buy(3, 1);
        let kit = b.item("kit");
        let revision = b.bom(&kit);
        b.make(&kit, &revision, 0);
        let id = b.sale(&kit, 1, 2);
        let mut c = case(b, other);
        c.s.policies[1].phantom = true;
        let base = plan(&c.s).unwrap();
        assert_eq!(
            base.requirement(&id).unwrap().projected_coverage_date,
            Some(day(0))
        );
        c.firm.insert(id);
        offer(c);
    }

    #[test]
    fn kit_with_an_unavailable_part_has_no_date() {
        for held in [false, true] {
            let (mut b, bolt) = buy(3, 0);
            let kit = kit(&mut b, &bolt);
            let mut c = case(b, kit);
            c.s.policies[1].phantom = true;
            if held {
                c.s.policies[0].requires_engineering_def = true;
            } else {
                c.s.policies[0].planning_method = mrp_core::PlanningMethod::None;
            }
            c.check(1, 0, &[Err(Reason::Horizon)], None);
        }
    }

    fn offer(c: Case) {
        plan(&c.s).unwrap();
        let answer = ctp(&c.s, &c.lines(1, 0, 1), &c.firm, c.options).unwrap();
        assert_eq!(answer.lines[0].date, Ok(day(0)));
        assert_eq!(answer.skipped_firm, 0);
    }

    #[test]
    fn firm_sale_with_parent() {
        let (mut b, n) = buy(3, 1);
        let other = b.item("other");
        b.buy(&other, 3);
        b.free_stock(&other, 4);
        let parent = b.sale(&n, 1, 10);
        let id = b.sale(&other, 4, 3);
        let mut c = case(b, n);
        c.s.demands[1].parent = Some(parent);
        c.firm.insert(id);
        offer(c);
    }

    #[test]
    fn shipped_firm_sale() {
        let (mut b, n) = buy(3, 1);
        let id = b.sale(&n, 0, 3);
        let mut c = case(b, n);
        c.s.demands[0].fulfilled_qty = 4.into();
        c.firm.insert(id);
        offer(c);
    }

    #[test]
    fn foreign_firm_release_without_local_policy() {
        let (mut b, n) = buy(3, 1);
        let cal = b.calendar(127);
        let site = b.site(&cal);
        let foreign = b.item_at("other", &site);
        let id = b.sales_release(&foreign, 4, 3);
        let mut c = case(b, n);
        c.s.sites[1].subsidiary_id = ExtKey("other".into());
        c.s.policies.pop();
        c.firm.insert(id);
        offer(c);
    }

    #[test]
    fn forecast_parent_retains_sale_when_counting_plans() {
        let (mut b, n) = buy(3, 5);
        let parent = b.forecast(&n, 10, 3);
        b.sales_release(&n, 4, 3);
        let mut s = b.build();
        s.demands[1].parent = Some(parent);
        plan(&s).unwrap();
        available(&s, &n, true, &[(0, 1)]);
    }

    #[test]
    fn partial_reservation_for_release_on_firm_purchase() {
        let (mut b, n) = buy(3, 1);
        let purchase = b.firm_planned_order(&n, 6, 3, OrderType::Purchase);
        let id = b.sales_release(&n, 4, 4);
        b.hard_allocation(&purchase, &id, 3);
        let mut c = case(b, n);
        c.firm.insert(id);
        available(&c.s, &c.n, false, &[(0, 1), (3, 3)]);
        offer(c);
    }
}

fn gears_with_loss(bolts: i32) -> Case {
    let mut c = gears(0, bolts, 100, &[], false, false);
    for policy in &mut c.s.policies {
        policy.whole_units = true;
    }
    for source in &mut c.s.sources {
        source.whole_units = true;
    }
    let make = &mut c.s.sources[1];
    make.operation_ids = vec![ExtKey("form".into())];
    make.operation_yields = vec![80.into()];
    c.s.boms[0].components[0].component_yield_pct = 80.into();
    c
}

#[test]
fn atp_open_and_planned_gears_with_loss() {
    let mut c = gears_with_loss(30);
    let mut b = SnapshotBuilder::default();
    let bolt = b.item("bolt");
    // The open job starts five and delivers four. Its input is already
    // gross in the snapshot. Ten bolts divided by 0.8 rounds up to 13.
    let job = b.work_order(&c.n, 4, 2, 4, Some(2));
    b.work_order_input(&job, &bolt, 13, 2);
    let extra = b.build();
    c.s.supplies = extra.supplies;
    c.s.supplies[0].start_qty = Some(5.into());
    c.s.demands = extra.demands;
    available(&c.s, &c.n, false, &[(0, 0), (4, 4)]);
    // The sale needs a second identical lot. Only its 13 bolts are optional.
    c.s.demands.extend(c.lines(8, 10, 1));
    available(&c.s, &bolt, false, &[(0, 17)]);
    available(&c.s, &bolt, true, &[(0, 4)]);
    available(&c.s, &c.n, true, &[(0, 0)]);
}

#[test]
fn ctp_four_gears_need_thirteen_bolts_and_ten_hours() {
    // Five starts require ten hours on a press with eight hours per day.
    // With twelve bolts the last bolt must arrive on day three first.
    gears_with_loss(13).check(4, 0, &[Ok(2)], Some(0));
    gears_with_loss(12).check(4, 0, &[Ok(5)], Some(0));
}
