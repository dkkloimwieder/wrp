use super::*;
struct Generator(u64);
impl Generator {
    fn take(&mut self, bound: u16) -> i32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        let [a, b, ..] = self.0.to_be_bytes();
        i32::from(u16::from_be_bytes([a, b]) % bound)
    }
}

// Preserve the exact pre-placement inputs for test 1's recorded JSON checksum.
pub(super) fn baseline(seed: u64) -> PlanningSnapshot {
    let mut g = Generator(seed + 1);
    let mut b = SnapshotBuilder::default();
    let mut input = CapacityInput::default();
    for name in ["W", "P"] {
        let stations = 1 + g.take(3);
        let hours = if g.take(2) == 0 { 8 } else { 16 };
        let limit = if g.take(2) == 0 { 90 } else { 100 };
        let mut c = center(hours, hours * H * i64::from(stations) * limit / 100);
        c.number = name.to_owned();
        c.dates.insert(day(g.take(10)), CapacityDay::default());
        input.work_centers.insert(key(name), c);
    }
    let raw = b.item("raw");
    b.buy(&raw, 2);
    let part = b.item("part");
    let a = b.item("A");
    let other = b.item("B");
    let mut leads = Vec::new();
    for node in [&a, &other, &part] {
        let rev = b.bom(node);
        b.component(
            &rev,
            if node == &part { &raw } else { &part },
            1 + g.take(2),
        );
        b.make(node, &rev, 1);
        let mut steps = Vec::new();
        let mut setup = 0;
        let mut unit = 0;
        for i in 0..1 + g.take(3) {
            let wc = if g.take(2) == 0 { "W" } else { "P" };
            let hour = 1 + g.take(4);
            let rate = 1 + g.take(2);
            setup += hour * 2;
            unit += 2 / rate;
            steps.push(CapacityOperation {
                bom_operation_id: key(&format!("{}-{i}", node.item_id.0)),
                work_center_id: key(wc),
                setup_s: (i64::from(hour) * H).into(),
                run_rate: rate.into(),
            });
        }
        leads.push((setup, unit));
        input.routes.insert(rev, steps);
        b.free_stock(node, g.take(3));
        for _ in 0..1 + g.take(3) {
            b.sale(node, 1 + g.take(8), g.take(15));
        }
        if g.take(3) == 0 {
            b.po(node, 1 + g.take(4), g.take(12));
        }
    }
    let mut s = b.build();
    s.calendars[0].workday_mask = 31;
    for (i, (setup, unit)) in leads.into_iter().enumerate() {
        let source = &mut s.sources[i + 1];
        source.lead_time_fixed_days = Some(Decimal::from(setup) / Decimal::from(32));
        source.lead_time_per_unit_days = Some(Decimal::from(unit) / Decimal::from(32));
        source.max_order_qty = Some((1 + g.take(6)).into());
        let policy = &mut s.policies[i + 1];
        if g.take(4) == 0 {
            policy.lot_sizing_rule = LotSizingRule::Poq;
            policy.period_order_days = Some(4);
        }
        policy.safety_stock_qty = g.take(3).into();
        policy.planning_time_fence_days = u32::from(g.take(2) != 0);
        policy.gr_processing_days = u32::from(g.take(2) != 0);
    }
    s.capacity = Some(input);
    s
}

use chrono::Datelike;
use mrp_core::{EnabledSupply, SupplyType};
fn offset(d: NaiveDate) -> i32 {
    i32::try_from((d - day(0)).num_days())
        .unwrap_or_else(|_| unreachable!("fixture date within i32 days"))
}

#[expect(clippy::unwrap_used, reason = "the fixture rows exist")]
pub(super) fn convert(mut s: PlanningSnapshot, r: &PlanningResult, half: bool) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let mut stored = BTreeMap::new();
    let mut selected = Vec::new();
    for (i, o) in r.planned_orders.iter().enumerate() {
        if half && i % 2 == 0 {
            continue;
        }
        selected.push(o);
        let receipt = offset(o.receipt_date);
        match o.order_type {
            OrderType::Work => {
                let start = offset(o.release_date);
                let days = (start..receipt)
                    .filter(|d| {
                        s.calendars[0].workday_mask
                            & (1 << day(*d).weekday().num_days_from_monday())
                            != 0
                    })
                    .count();
                let job = b.work_order(
                    &o.node,
                    o.quantity,
                    start,
                    receipt,
                    Some(
                        u32::try_from(days)
                            .unwrap_or_else(|_| unreachable!("fixture duration within u32 days")),
                    ),
                );
                for req in &r.requirements {
                    if req.enables_supply == Some(EnabledSupply::PlannedOrder(o.id)) {
                        b.work_order_input(
                            &job,
                            &req.node,
                            req.required_qty,
                            offset(req.need_date),
                        );
                    }
                }
                for l in r
                    .planned_order_loads
                    .iter()
                    .filter(|l| l.planned_order_id == o.id)
                {
                    stored
                        .entry((o.id, &l.bom_operation_id))
                        .or_insert_with(|| StoredOperation {
                            work_center_id: l.work_center_id.clone(),
                            days: BTreeMap::new(),
                        })
                        .days
                        .insert(l.load_date, l.load_s);
                }
            }
            OrderType::Purchase => {
                b.po(&o.node, o.quantity, receipt);
            }
            OrderType::Transfer => unreachable!("no transfers in generated shop"),
        }
    }
    let extra = b.build();
    for (mut row, o) in extra.supplies.into_iter().zip(selected) {
        if row.supply_type == SupplyType::PurchaseOrderLine {
            row.id.0.insert_str(0, "converted-");
        }
        // As the extraction does, an order keeps the date of its first need.
        let need = r
            .peggings
            .iter()
            .filter(|p| p.supply == mrp_core::SupplyRef::Planned(o.id))
            .map(|p| r.requirements[usize::try_from(p.requirement_id.0).unwrap() - 1].need_date)
            .min();
        let site = mrp_core::Calendar::new(&s.calendars[0]);
        let policy = s.policies.iter().find(|p| p.item_id == o.node.item_id);
        let gr_days = policy.unwrap().gr_processing_days;
        let due = mrp_core::schedule::due_date(&site, o.receipt_date, need, gr_days).unwrap();
        row.wanted_date = Some(due).filter(|date| *date < o.receipt_date);
        row.mrp_dates = o
            .mrp_start_date
            .zip(o.mrp_due_date)
            .map(|(start, due)| mrp_core::MrpDates { start, due });
        row.bom_id = o.bom_id.clone();
        row.vendor_id = o.vendor_id.clone();
        row.available_date = Some(o.available_date);
        row.gr_processing_days = gr_days;
        s.supplies.push(row);
    }
    s.demands.extend(extra.demands);
    if let Some(c) = &mut s.capacity {
        c.stored_operations.extend(stored.into_values());
    }
    s
}

fn cases() -> u64 {
    let cases = std::env::var("MRP_CAPACITY_CASES").map_or(1000, |v| v.parse().unwrap_or_default());
    assert!(cases > 0, "MRP_CAPACITY_CASES must be a positive integer");
    cases
}
fn loaded(seed: u64) -> PlanningSnapshot {
    let mut s = baseline(seed);
    // The builder created these purchases before the site and policy were finalized.
    let site = mrp_core::Calendar::new(&s.calendars[0]);
    for po in &mut s.supplies {
        let Some(policy) = s.policies.iter().find(|p| p.item_id == po.node.item_id) else {
            unreachable!("fixture purchase has a policy")
        };
        let Some(receipt) = po.fixed_receipt_date else {
            unreachable!("fixture purchase has a date")
        };
        po.gr_processing_days = policy.gr_processing_days;
        po.available_date = Some(
            mrp_core::schedule::add_gr_days(&site, receipt, po.gr_processing_days)
                .unwrap_or_else(|_| unreachable!("fixture calendar has weekly openings")),
        );
    }
    let mut g = Generator(seed + 301);
    for wc in ["W", "P"] {
        cap(&mut s).stored_operations.push(stored(
            wc,
            day(g.take(6)),
            i64::from(1 + g.take(40)) * H,
        ));
    }
    s
}

// Read the calendar between the two endpoints independently of the walk.
fn check_consecutive(seed: u64, wc: &WorkCenterCapacity, rows: &[&mrp_core::PlannedOrderLoad]) {
    let first = rows[0].load_date;
    let last = rows[rows.len() - 1].load_date;
    let expected = first
        .iter_days()
        .skip(1)
        .take_while(|&d| d < last)
        .filter_map(|date| {
            let hours = wc.on(date);
            let share = hours.station_s.min(hours.bucket_s);
            (share > 0).then_some((date, share))
        });
    let actual = rows
        .iter()
        .filter(|l| first < l.load_date && l.load_date < last)
        .map(|l| (l.load_date, l.load_s));
    assert_eq!(
        actual.collect::<Vec<_>>(),
        expected.collect::<Vec<_>>(),
        "seed {seed}, {rows:?}"
    );
}

// These plants have only free stock, purchases and planned work.
// Check the balance immediately before this split on its material date.
#[expect(clippy::unwrap_used, reason = "the fixture rows exist")]
fn restores_floor(s: &PlanningSnapshot, r: &PlanningResult, lot: &mrp_core::PlannedOrder) -> bool {
    let due = lot.mrp_due_date.unwrap();
    let node = &lot.node;
    let policy = s
        .policies
        .iter()
        .find(|p| p.item_id == node.item_id && p.site_location_id == node.site_location_id)
        .unwrap();
    let stock: Decimal = s
        .opening_stock
        .iter()
        .filter(|b| &b.node == node)
        .map(|b| b.free_qty)
        .sum();
    let purchases: Decimal = s
        .supplies
        .iter()
        .filter(|p| &p.node == node && p.available_date.is_some_and(|d| d <= due))
        .map(|p| p.remaining_qty)
        .sum();
    let prior: Decimal = r
        .planned_orders
        .iter()
        .filter(|o| &o.node == node && o.id < lot.id && o.mrp_due_date <= Some(due))
        .map(|o| o.quantity)
        .sum();
    let used: Decimal = r
        .requirements
        .iter()
        .filter(|row| {
            let date = match row.enables_supply {
                Some(mrp_core::EnabledSupply::PlannedOrder(id)) => r
                    .planned_orders
                    .iter()
                    .find(|o| o.id == id)
                    .unwrap()
                    .mrp_start_date
                    .unwrap(),
                _ => row.need_date,
            };
            &row.node == node && date <= due
        })
        .map(|r| r.required_qty)
        .sum();
    let balance = stock + purchases + prior - used;
    due < lot.available_date
        && policy.safety_stock_qty > Decimal::ZERO
        && balance < policy.safety_stock_qty
        && balance + lot.quantity > Decimal::ZERO
}

#[test]
fn capacity_12_random_load_and_sequence() {
    let mut full = 0;
    let mut overbooked = 0;
    let mut positive = 0;
    for seed in 0..cases() {
        let mut s = loaded(seed);
        let r = plan(&s).unwrap();
        let c = s.capacity.as_ref().unwrap();
        let mut totals = BTreeMap::new();
        for op in &c.stored_operations {
            for (&date, &seconds) in &op.days {
                totals.entry((&op.work_center_id, date)).or_insert((0, 0)).0 += seconds;
            }
        }
        let mut station = BTreeMap::new();
        let mut operations = BTreeMap::new();
        for l in &r.planned_order_loads {
            assert!(l.load_s > 0);
            let wc = &c.work_centers[&l.work_center_id];
            let hours = wc.on(l.load_date);
            assert!([8 * H, 16 * H].contains(&hours.station_s));
            let used = station
                .entry((l.planned_order_id, l.load_date))
                .or_insert(0);
            *used += l.load_s * (16 * H / hours.station_s);
            assert!(*used <= 16 * H, "seed {seed}");
            totals
                .entry((&l.work_center_id, l.load_date))
                .or_insert((0, 0))
                .1 += l.load_s;
            operations
                .entry((l.planned_order_id, &l.bom_operation_id))
                .or_insert_with(Vec::new)
                .push(l);
        }
        let expected: Vec<_> = totals
            .into_iter()
            .map(|((id, date), (existing, new))| {
                let capacity = c.work_centers[id].on(date).bucket_s;
                assert!(new <= (capacity - existing).max(0), "seed {seed}");
                mrp_core::CapacityLoad {
                    work_center_id: id.clone(),
                    load_date: date,
                    capacity_s: capacity,
                    existing_s: existing,
                    load_s: existing + new,
                }
            })
            .collect();
        assert_eq!(r.capacity_loads, expected, "seed {seed}");
        full += usize::from(expected.iter().any(|l| l.load_s == l.capacity_s));
        overbooked += usize::from(expected.iter().any(|l| l.load_s > l.capacity_s));
        positive += usize::from(
            expected
                .iter()
                .any(|l| l.capacity_s > 0 && l.load_s >= l.capacity_s),
        );
        let needs = mrp_core::plan_compact(&s).unwrap().first_needs();
        for o in &r.planned_orders {
            // A lot without hours is late.
            let booked = r
                .planned_order_loads
                .iter()
                .any(|l| l.planned_order_id == o.id);
            if let Some(need) = needs.get(&o.id)
                && o.bom_revision_id.is_some()
                && o.trigger_type == mrp_core::TriggerType::MrpShortage
            {
                let on_time = o.available_date <= *need;
                if booked != on_time {
                    assert!(!booked && restores_floor(&s, &r, o), "seed {seed}, {o:?}");
                }
            }
            if let Some(rev) = o.bom_revision_id.as_ref().filter(|_| booked) {
                let mut prev = o.release_date;
                for step in &c.routes[rev] {
                    let rows = operations.remove(&(o.id, &step.bom_operation_id)).unwrap();
                    check_consecutive(seed, &c.work_centers[&step.work_center_id], &rows);
                    let mut total = 0;
                    for l in rows {
                        assert_eq!(l.work_center_id, step.work_center_id);
                        assert!(
                            l.load_date >= prev && l.load_date < o.receipt_date,
                            "seed {seed}"
                        );
                        prev = l.load_date;
                        total += l.load_s;
                    }
                    assert_eq!(total, step.required_s(o.quantity).unwrap());
                }
            }
        }
        assert!(operations.is_empty());
        s.demands.reverse();
        s.policies.reverse();
        s.sources.reverse();
        s.supplies.reverse();
        s.boms.reverse();
        cap(&mut s).stored_operations.reverse();
        assert_eq!(r, plan(&s).unwrap(), "seed {seed}");
    }
    eprintln!(
        "{} seeds with full days {full}, overbooked {overbooked}, at or above positive capacity {positive}",
        cases()
    );
}
#[derive(Default, Debug)]
struct Counts {
    cases: u64,
    lots: usize,
    units: Decimal,
    by_item: BTreeMap<String, (usize, Decimal)>,
}
impl Counts {
    fn add<'a>(&mut self, orders: impl IntoIterator<Item = &'a mrp_core::PlannedOrder>) {
        let start = self.lots;
        for o in orders {
            self.lots += 1;
            self.units += o.quantity;
            let (lots, units) = self.by_item.entry(o.node.item_id.0.clone()).or_default();
            *lots += 1;
            *units += o.quantity;
        }
        self.cases += u64::from(self.lots > start);
    }
}

// Count a make lot once if its planned availability misses any need it supplies.
fn late_and_delayed(r: &PlanningResult) -> (usize, usize) {
    let needs: BTreeMap<_, _> = r
        .requirements
        .iter()
        .map(|row| (row.id, row.need_date))
        .collect();
    let late = r
        .planned_orders
        .iter()
        .filter(|o| {
            o.order_type == OrderType::Work
                && r.peggings.iter().any(|p| {
                    p.supply == mrp_core::SupplyRef::Planned(o.id)
                        && o.available_date > needs[&p.requirement_id]
                })
        })
        .count();
    (
        late,
        r.actions
            .iter()
            .filter(|a| a.action_type == ActionType::CapacityDelay)
            .count(),
    )
}

#[test]
fn a_buffer_changes_only_dates() {
    for seed in 0..cases() {
        let mut s = loaded(seed);
        // Keep the random routes, lot limits, fences, calendars and occupied hours.
        s.demands.truncate(1);
        let mut g = Generator(seed + 101);
        s.demands[0].quantity = (1 + g.take(24)).into();
        s.supplies.clear();
        s.opening_stock.clear();
        for bom in &mut s.boms {
            bom.components.clear();
        }
        for policy in &mut s.policies {
            policy.safety_stock_qty = Decimal::ZERO;
        }
        let zero = plan(&s).unwrap();
        assert_eq!(zero.requirements.len(), 1);
        assert!(!zero.planned_orders.is_empty());
        cap(&mut s).capacity_buffer_days = 1;
        let one = plan(&s).unwrap();
        // The buffer of one lot can take the hours of the next one. The lots stay.
        let lots = |r: &PlanningResult| -> Vec<_> {
            let rows = r.planned_orders.iter();
            rows.map(|o| (o.id, o.item_source_id.clone(), o.quantity))
                .collect()
        };
        assert_eq!(lots(&one), lots(&zero), "seed {seed}");
    }
}

#[test]
fn capacity_13_convert_and_replan() {
    let mut before: [Counts; 3] = Default::default();
    let mut all: [Counts; 3] = Default::default();
    let mut half: [Counts; 3] = Default::default();
    let mut only = Vec::new();
    let mut more_late = 0;
    let mut more_delays = 0;
    let mut either = 0;
    let mut omitted: [Counts; 3] = Default::default();
    for seed in 0..cases() {
        let mut repeated = [false; 3];
        let mut unbuffered = (0, 0);
        for i in 0..3 {
            let mut s = loaded(seed);
            if i == 0 {
                s.capacity = None;
            } else if i == 2 {
                cap(&mut s).capacity_buffer_days = 1;
            }
            let r = plan(&s).unwrap();
            if i == 1 {
                unbuffered = late_and_delayed(&r);
            } else if i == 2 {
                let (late, delays) = late_and_delayed(&r);
                more_late += usize::from(late > unbuffered.0);
                more_delays += usize::from(delays > unbuffered.1);
                either += usize::from(late > unbuffered.0 || delays > unbuffered.1);
            }
            before[i].add(&r.planned_orders);
            let again = plan(&convert(s.clone(), &r, false)).unwrap();
            all[i].add(&again.planned_orders);
            half[i].add(&plan(&convert(s, &r, true)).unwrap().planned_orders);
            omitted[i].add(r.planned_orders.iter().step_by(2));
            repeated[i] = !again.planned_orders.is_empty();
            if repeated[i] {
                if i > 0 && !repeated[0] {
                    only.push((i, seed));
                }
                eprintln!(
                    "seed {seed} mode {i} repeated {:?}",
                    again
                        .planned_orders
                        .iter()
                        .map(|o| (&o.node.item_id.0, o.quantity, o.trigger_type))
                        .collect::<Vec<_>>()
                );
            }
        }
    }
    eprintln!(
        "{} seeds off/buffer 0/buffer 1 initial {before:?}, full {all:?}, half {half:?}, omitted {omitted:?}, only {only:?}",
        cases()
    );
    eprintln!(
        "Competing groups: {more_late} cases with more late make lots, {more_delays} with more capacity delays, {either} with either increase"
    );
    // Without the values of the simulation, a few parts are needed before their orders.
    assert!(all[0].cases <= cases().div_ceil(500));
    for (on, first) in all[1..].iter().zip(&before[1..]) {
        assert!(on.units * Decimal::ONE_THOUSAND < first.units * Decimal::from(6));
    }
}

/// The same without a safety stock. The rest is a small open rest that can come sooner than
/// the complete quantity, so MRP does not wait for the late order.
#[test]
fn converted_orders_without_a_safety_stock_are_almost_never_ordered_again() {
    for buffer in [0, 1] {
        let mut before = Decimal::ZERO;
        let mut again = Decimal::ZERO;
        for seed in 0..cases() {
            let mut s = loaded(seed);
            cap(&mut s).capacity_buffer_days = buffer;
            for policy in &mut s.policies {
                policy.safety_stock_qty = Decimal::ZERO;
            }
            let units = |r: &PlanningResult| -> Decimal {
                r.planned_orders.iter().map(|o| o.quantity).sum()
            };
            let r = plan(&s).unwrap();
            before += units(&r);
            again += units(&plan(&convert(s, &r, false)).unwrap());
        }
        eprintln!("buffer {buffer}: {again} of {before} units again");
        assert!(again * Decimal::ONE_THOUSAND < before, "{again} {before}");
    }
}

#[test]
fn review_7_purchase_receipt_includes_processing() {
    let s = loaded(2);
    let po = s.supplies.iter().find(|r| r.id == key("po-20")).unwrap();
    assert_eq!(po.available_date, Some(day(9)));
    assert_eq!(po.gr_processing_days, 1);
}

// Generated in a detached worktree at 7303a42 by appending this test to
// capacity/random.rs and running cargo test -p mrp-core --test capacity
// default_plan_digests with zero expectations. Record the two actual values.
// FNV-1a over consecutive compact JSON results in seed order, one digest per mode.
// The second value changed when MRP began to place the hours by date, and again when the
// first receipt began to serve the lot with the first hours.
#[test]
fn default_plan_digests() {
    let mut digests = [0xcbf29ce484222325_u64; 2];
    for seed in 0..1000 {
        let mut s = loaded(seed);
        // Exercise fractional split quantities as well as whole-unit lots.
        s.demands[0].quantity += Decimal::new(25, 2);
        s.sources[1].min_order_qty = Decimal::new(15, 1);
        s.sources[1].max_order_qty = Some(5.into());
        assert!(
            s.supplies
                .iter()
                .all(|r| r.available_date <= Some(s.calc_horizon_date))
        );
        add_plan_digests(s, &mut digests).unwrap();
    }
    assert_eq!(
        digests,
        [6_150_294_441_070_626_383, 13_200_587_712_302_910_974]
    );
}

fn add_plan_digests(
    mut snapshot: PlanningSnapshot,
    digests: &mut [u64; 2],
) -> Result<(), Box<dyn std::error::Error>> {
    let capacity = snapshot.capacity.take();
    for (digest, mode) in digests.iter_mut().zip([None, capacity]) {
        snapshot.capacity = mode;
        let result = plan(&snapshot)?;
        let json = serde_json::to_string(&result)?;
        assert_eq!(
            serde_json::to_string(&mrp_core::plan_compact(&snapshot)?)?,
            json
        );
        for byte in json_without_start_qty(&result, &json).bytes() {
            *digest = (*digest ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    Ok(())
}

#[test]
fn early_purchases_make_no_need_later() {
    let mut moved = 0;
    for seed in 0..500 {
        let mut s = loaded(seed);
        let capacity = s.capacity.take();
        for mode in [None, capacity] {
            s.capacity = mode;
            for policy in &mut s.policies {
                policy.order_early_days = 0;
            }
            let without = plan(&s).unwrap();
            for policy in &mut s.policies {
                policy.order_early_days = 1 + u32::try_from(seed % 7).unwrap();
            }
            let with = plan(&s).unwrap();
            // The part has no safety stock, so its orders have the same units.
            assert_eq!(with.planned_orders.len(), without.planned_orders.len());
            for (late, early) in without.planned_orders.iter().zip(&with.planned_orders) {
                assert_eq!(early.quantity, late.quantity, "seed {seed}");
                assert_eq!(early.required_release_date, late.required_release_date);
                assert_eq!(early.past_due, late.past_due, "seed {seed}");
                if late.order_type == OrderType::Purchase {
                    assert!(early.available_date <= late.available_date, "seed {seed}");
                    moved += usize::from(early.available_date < late.available_date);
                } else {
                    assert_eq!(early.available_date, late.available_date, "seed {seed}");
                }
            }
            for (late, early) in without.requirements.iter().zip(&with.requirements) {
                assert_eq!(early.id, late.id);
                let dates = [late, early].map(|row| row.projected_coverage_date);
                assert!(dates[1] <= dates[0], "seed {seed}: {dates:?}");
            }
        }
    }
    assert!(moved > 100, "{moved} early purchases");
}

#[test]
fn yields_reach_every_order_and_booking() {
    for seed in 0..200 {
        let mut s = loaded(seed);
        for (source, yield_pct) in s
            .sources
            .iter_mut()
            .filter(|s| s.source_type == mrp_core::SourceType::Make)
            .zip([950, 333, 1000, 805].into_iter().cycle())
        {
            source.operation_yields = vec![Decimal::new(yield_pct, 1)];
        }
        let capacity = s.capacity.take();
        for mode in [None, capacity] {
            s.capacity = mode;
            let result = plan(&s).unwrap();
            assert_eq!(result, mrp_core::plan_compact(&s).unwrap().into_owned());
            for order in &result.planned_orders {
                let source = s.sources.iter().find(|x| x.id == order.item_source_id);
                let source = source.unwrap();
                assert_eq!(order.quantity, source.good_units(order.start_qty).unwrap());
                assert!(
                    source
                        .max_order_qty
                        .is_none_or(|max| order.start_qty <= max)
                );
                let Some(input) = s.capacity.as_ref().filter(|_| {
                    result
                        .planned_order_loads
                        .iter()
                        .any(|l| l.planned_order_id == order.id)
                }) else {
                    continue;
                };
                for (index, step) in input.routes[order.bom_revision_id.as_ref().unwrap()]
                    .iter()
                    .enumerate()
                {
                    let booked: i64 = result
                        .planned_order_loads
                        .iter()
                        .filter(|l| {
                            l.planned_order_id == order.id
                                && l.bom_operation_id == step.bom_operation_id
                        })
                        .map(|l| l.load_s)
                        .sum();
                    assert_eq!(
                        booked,
                        step.required_s(if index == 0 {
                            order.start_qty
                        } else {
                            order.start_qty * source.operation_yields[0] / Decimal::ONE_HUNDRED
                        })
                        .unwrap()
                    );
                }
            }
        }
    }
}

// Recorded on f3948a6. Cover paths absent from the random shop in both modes.
#[test]
fn transfer_phantom_and_cycle_digests() {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let kit = b.item("kit");
    let part = b.item("part");
    let origin = b.site(&key("daily"));
    let remote = b.item_at("part", &origin);
    let route = b.bom(&product);
    b.component(&route, &kit, 1);
    b.make(&product, &route, 1);
    let parts = b.bom(&kit);
    b.component(&parts, &part, 2);
    b.make(&kit, &parts, 0);
    b.transfer(&part, &origin, 1);
    b.buy(&remote, 3);
    b.forecast(&product, 7, 4);
    let sale = b.sale(&product, 3, 3);
    let reserved = b.hard_inventory(&product, 1);
    b.hard_allocation(&reserved, &sale, 1);
    let mut project = product.clone();
    project.demand_pool_id = key("project");
    b.sale(&project, 2, 3);
    b.po(&project, 1, 1);

    // Historical jobs can depend on one another even with purchase routes.
    let a = b.item("a");
    let other = b.item("b");
    b.buy(&a, 20);
    b.buy(&other, 20);
    let first = b.work_order(&a, 1, 0, 2, Some(2));
    let second = b.work_order(&other, 1, 0, 1, Some(1));
    b.work_order_input(&first, &other, 1, 0);
    b.work_order_input(&second, &a, 1, 0);
    // Both pools have unassigned receipts before the cycle messages.
    b.po(&a, 1, 8);
    b.po(&other, 2, 8);
    b.sale(&other, 1, 12);

    let mut snapshot = b.build();
    snapshot.policies[1].phantom = true;
    snapshot.opening_stock[0].expiring.insert(
        key("lot"),
        mrp_core::ExpiringStock {
            free_qty: 1.into(),
            last_usable_date: day(1),
        },
    );
    snapshot.policies[0].pool_isolated = true;
    let mut input = CapacityInput::default();
    input.routes.insert(route, vec![op("weld", "W", 16)]);
    input.work_centers.insert(key("W"), center(8, 8 * H));
    snapshot.capacity = Some(input);
    let mut digests = [0xcbf29ce484222325_u64; 2];
    add_plan_digests(snapshot, &mut digests).unwrap();
    assert_eq!(
        digests,
        [10_908_120_583_975_148_207, 539_279_054_748_804_851]
    );
}
