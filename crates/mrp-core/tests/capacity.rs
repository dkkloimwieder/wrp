//! Capacity in MRP, revision 2. Day zero is Monday.
use chrono::NaiveDate;
use mrp_core::{
    ActionType, CapacityDay, CapacityInput, CapacityOperation, ExistingOrder, ExtKey,
    LotSizingRule, OrderType, PlanError, PlanningMethod, PlanningResult, PlanningSnapshot,
    ReleasedOperation, RemainingOperation, StoredOperation, WorkCenterCapacity,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal;
use std::collections::BTreeMap;

#[path = "capacity/buffer.rs"]
mod buffer;
#[path = "capacity/random.rs"]
mod random;

const H: i64 = 3600;
fn key(s: &str) -> ExtKey {
    ExtKey(s.into())
}
fn center(hours: i64, bucket: i64) -> WorkCenterCapacity {
    let mut weekly = [CapacityDay::default(); 7];
    weekly[..5].fill(CapacityDay {
        station_s: hours * H,
        bucket_s: bucket,
    });
    WorkCenterCapacity {
        number: "Mill".into(),
        unlimited: false,
        weekly,
        dates: BTreeMap::new(),
    }
}
fn released(
    open_h: i64,
    booked: &[(i32, i64)],
) -> Result<(Vec<StoredOperation>, BTreeMap<ExtKey, i64>), PlanError> {
    let booked = booked.iter().map(|&(d, h)| (day(d), h * H)).collect();
    let work_center_id = key("W");
    let mut c = CapacityInput::default();
    c.add_released_order(
        [ReleasedOperation {
            work_center_id: &work_center_id,
            open_s: open_h * H,
            booked: &booked,
        }],
        day(3),
    )?;
    Ok((c.stored_operations, c.past_open_s))
}

#[test]
fn a_released_order_keeps_its_booked_days_and_counts_older_hours_apart() -> Result<(), PlanError> {
    let past = |hours: i64| BTreeMap::from([(key("W"), hours * H)]);
    let days = |rows: &[(i32, i64)]| {
        vec![StoredOperation {
            work_center_id: key("W"),
            days: rows.iter().map(|&(d, h)| (day(d), h * H)).collect(),
        }]
    };
    let plan = [(2, 8), (3, 8), (4, 2)];
    // The work waits, is on time, and is done early.
    assert_eq!(released(18, &plan)?, (days(&plan[1..]), past(8)));
    assert_eq!(released(10, &plan)?, (days(&plan[1..]), BTreeMap::new()));
    assert_eq!(released(0, &plan)?, (days(&plan[1..]), BTreeMap::new()));
    // All booked days are over, and the lot is still open.
    assert_eq!(released(5, &plan[..1])?, (vec![], past(5)));
    // The lot was late when the plan released it.
    assert_eq!(released(18, &[])?, (vec![], BTreeMap::new()));
    assert!(released(-1, &plan).is_err());
    assert!(released(1, &[(4, -1)]).is_err());
    Ok(())
}

#[test]
fn past_open_seconds_need_a_known_center_and_no_minus() {
    for (center, seconds, valid) in [("W", 5, true), ("W", -1, false), ("other", 5, false)] {
        let mut s = shop(8, 1, 10);
        cap(&mut s).past_open_s.insert(key(center), seconds);
        assert_eq!(plan(&s).is_ok(), valid, "{center} {seconds}");
    }
}

fn op(name: &str, wc: &str, hours: i64) -> CapacityOperation {
    CapacityOperation {
        bom_operation_id: key(name),
        work_center_id: key(wc),
        setup_s: ((hours - 1) * H).into(),
        run_rate: Decimal::ONE,
    }
}
fn shop(hours: i64, n: i32, due: i32) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("product");
    let rev = b.bom(&item);
    b.make(
        &item,
        &rev,
        u32::try_from((hours + 15) / 16)
            .unwrap_or_else(|_| unreachable!("small positive fixture lead")),
    );
    if n > 0 {
        b.sale(&item, n, due);
    }
    let mut s = b.build();
    s.calendars[0].workday_mask = 31;
    s.sources[0].max_order_qty = Some(Decimal::ONE);
    let mut c = CapacityInput::default();
    c.routes.insert(rev, vec![op("weld", "W", hours)]);
    c.work_centers.insert(key("W"), center(16, 16 * H));
    s.capacity = Some(c);
    s
}
fn cap(s: &mut PlanningSnapshot) -> &mut CapacityInput {
    s.capacity
        .as_mut()
        .unwrap_or_else(|| unreachable!("shop must have capacity"))
}

// The recorded checksums are older than planned yields. Both quantities must be
// equal at a whole yield, and all other text must be as before.
fn json_without_start_qty(result: &PlanningResult, json: &str) -> String {
    for order in &result.planned_orders {
        assert_eq!(order.start_qty.to_string(), order.quantity.to_string());
    }
    let mut parts = json.split(",\"start_qty\":\"");
    let mut old = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        old += part.split_once('"').map_or("", |(_, rest)| rest);
    }
    old
}

#[test]
fn capacity_01_old_snapshots_and_disabled_plans() {
    let mut checksum = 0u64;
    for seed in 0..1000 {
        let mut s = random::baseline(seed);
        s.capacity = None;
        let old = serde_json::to_string(&s).unwrap();
        assert!(!old.contains("\"capacity\""));
        let r = plan(&s).unwrap();
        assert_eq!(r, plan(&serde_json::from_str(&old).unwrap()).unwrap());
        let json = json_without_start_qty(&r, &serde_json::to_string(&r).unwrap());
        assert!(!json.contains("load_s"));
        for byte in json.bytes() {
            checksum = checksum.wrapping_mul(31).wrapping_add(u64::from(byte));
        }
    }
    // The ordered JSON includes the MRP dates.
    assert_eq!(checksum, 14_348_975_795_465_268_890);
}

#[test]
fn capacity_02_many_stations_preserve_dates_unless_rounding_adds_a_day() {
    for h in [1, 16, 17, 32, 51] {
        let mut s = shop(h, 5, 8);
        cap(&mut s)
            .work_centers
            .insert(key("W"), center(16, 100 * H));
        let r = plan(&s).unwrap();
        s.capacity = None;
        assert_eq!(r.planned_orders, plan(&s).unwrap().planned_orders);
    }

    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let part = b.item("part");
    let raw = b.item("raw");
    let assembly = b.bom(&product);
    let fabrication = b.bom(&part);
    b.component(&assembly, &part, 1);
    b.component(&fabrication, &raw, 1);
    b.make(&product, &assembly, 1);
    b.make(&part, &fabrication, 2);
    b.buy(&raw, 1);
    b.sale(&product, 1, 8);
    let mut s = b.build();
    s.calendars[0].workday_mask = 31;
    // Two one-hour runs per route, plus 14 and 18 hours of setup respectively.
    for (source, setup) in s.sources.iter_mut().zip([14, 18]) {
        source.lead_time_fixed_days = Some(Decimal::from(setup) / Decimal::from(16));
        source.lead_time_per_unit_days = Some(Decimal::from(2) / Decimal::from(16));
    }
    let off = plan(&s).unwrap();
    let mut c = CapacityInput::default();
    for wc in ["W", "P"] {
        c.work_centers.insert(key(wc), center(16, 160 * H));
    }
    c.routes
        .insert(assembly, vec![op("weld", "W", 10), op("paint", "P", 6)]);
    c.routes
        .insert(fabrication, vec![op("cut", "W", 12), op("polish", "P", 8)]);
    s.capacity = Some(c);
    let mut on = plan(&s).unwrap();
    assert_eq!(on.planned_orders.len(), 3);
    assert_eq!(on.planned_order_loads.len(), 5);
    on.planned_order_loads.clear();
    on.capacity_loads.clear();
    assert_eq!(on, off);

    // Move half a second between operations, keeping the route at exactly 16 hours.
    let mut s = shop(16, 1, 8);
    let c = cap(&mut s);
    c.work_centers.insert(key("W"), center(16, 160 * H));
    let route = c.routes.values_mut().next().unwrap();
    *route = vec![op("weld", "W", 8), op("paint", "W", 8)];
    route[0].setup_s += Decimal::new(5, 1);
    route[1].setup_s -= Decimal::new(5, 1);
    let on = plan(&s).unwrap();
    s.capacity = None;
    let off = plan(&s).unwrap();
    assert_dates(&off, &[(7, 7, 8)]);
    // Rounding each operation up puts one second on the preceding Friday.
    assert_dates(&on, &[(4, 4, 8)]);
    assert_eq!(
        loads(&on),
        [
            (1, "paint", day(7), 8 * H),
            (1, "weld", day(4), 1),
            (1, "weld", day(7), 8 * H),
        ]
    );
}

#[test]
fn capacity_07_saturday_overtime() {
    let mut s = shop(20, 1, 7);
    let regular = plan(&s).unwrap();
    assert_dates(&regular, &[(3, 3, 7)]);
    assert_eq!(
        loads(&regular),
        [(1, "weld", day(3), 4 * H), (1, "weld", day(4), 16 * H)]
    );
    cap(&mut s)
        .work_centers
        .get_mut(&key("W"))
        .unwrap()
        .dates
        .insert(
            day(5),
            CapacityDay {
                station_s: 8 * H,
                bucket_s: 8 * H,
            },
        );
    let r = plan(&s).unwrap();
    assert_dates(&r, &[(4, 4, 7)]);

    assert_eq!(r.planned_orders[0].release_date, day(4));
    assert_eq!(
        loads(&r),
        [(1, "weld", day(4), 12 * H), (1, "weld", day(5), 8 * H)]
    );
}

#[test]
fn capacity_18_downtime_ends_search() {
    let mut s = shop(1, 1, 1);
    let c = cap(&mut s).work_centers.get_mut(&key("W")).unwrap();
    c.dates = (0..=2010)
        .map(|d| (day(d), CapacityDay::default()))
        .collect();
    assert!(plan(&s).unwrap_err().to_string().contains("Mill"));
}

fn stored(wc: &str, date: NaiveDate, seconds: i64) -> StoredOperation {
    StoredOperation {
        work_center_id: key(wc),
        days: BTreeMap::from([(date, seconds)]),
    }
}
fn loads(r: &PlanningResult) -> Vec<(u64, &str, NaiveDate, i64)> {
    r.planned_order_loads
        .iter()
        .map(|l| {
            (
                l.planned_order_id.0,
                l.bom_operation_id.0.as_str(),
                l.load_date,
                l.load_s,
            )
        })
        .collect()
}
fn assert_dates(r: &PlanningResult, expected: &[(i32, i32, i32)]) {
    assert_eq!(r.planned_orders.len(), expected.len());
    for (o, &(required, release, receipt)) in r.planned_orders.iter().zip(expected) {
        assert_eq!(
            (
                o.required_release_date,
                o.release_date,
                o.receipt_date,
                o.available_date
            ),
            (day(required), day(release), day(receipt), day(receipt))
        );
    }
}
fn dates(r: &PlanningResult) -> Vec<NaiveDate> {
    let mut v: Vec<_> = r.planned_orders.iter().map(|o| o.available_date).collect();
    v.sort();
    v
}

#[test]
fn row_214_full_thursday_discards_friday() {
    let mut s = shop(20, 1, 7);
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(3), 16 * H));
    let r = plan(&s).unwrap();
    assert_eq!(
        loads(&r),
        [(1, "weld", day(1), 4 * H), (1, "weld", day(2), 16 * H)]
    );
    assert_dates(&r, &[(1, 1, 3)]);
    assert!(r.capacity_loads.iter().all(|l| l.load_date != day(4)));
}

#[test]
fn row_215_restart_with_thursdays_free_hours() {
    let mut s = shop(40, 1, 7);
    let c = cap(&mut s);
    c.work_centers.insert(key("W"), center(16, 32 * H));
    c.stored_operations.push(stored("W", day(3), 20 * H));
    assert_eq!(
        loads(&plan(&s).unwrap()),
        [
            (1, "weld", day(1), 12 * H),
            (1, "weld", day(2), 16 * H),
            (1, "weld", day(3), 12 * H),
        ]
    );
}

#[test]
fn row_216_closed_weekend_keeps_friday_and_monday_together() {
    let s = shop(20, 1, 8);
    assert_eq!(
        loads(&plan(&s).unwrap()),
        [(1, "weld", day(4), 4 * H), (1, "weld", day(7), 16 * H)]
    );
}

#[test]
fn row_217_restart_weld_keeps_friday_paint() {
    let mut s = shop(20, 1, 7);
    let c = cap(&mut s);
    c.work_centers.insert(key("P"), center(16, 16 * H));
    c.routes
        .values_mut()
        .next()
        .unwrap()
        .push(op("paint", "P", 6));
    c.stored_operations.push(stored("W", day(3), 16 * H));
    let r = plan(&s).unwrap();
    assert_eq!(
        loads(&r),
        [
            (1, "paint", day(4), 6 * H),
            (1, "weld", day(1), 4 * H),
            (1, "weld", day(2), 16 * H),
        ]
    );
    assert_dates(&r, &[(1, 1, 7)]);
}

#[test]
fn row_218_forward_restart_after_full_tuesday() {
    let mut s = shop(20, 1, 2);
    cap(&mut s)
        .stored_operations
        .extend([stored("W", day(0), 12 * H), stored("W", day(1), 16 * H)]);
    let r = plan(&s).unwrap();
    assert!(loads(&r).is_empty());
    assert_dates(&r, &[(0, 0, 4)]);
    let delay = r
        .actions
        .iter()
        .find(|a| a.action_type == ActionType::CapacityDelay)
        .unwrap();
    assert_eq!(
        (delay.suggested_date, delay.scheduled_date),
        (Some(day(2)), Some(day(4)))
    );
    assert!(delay.reason.contains("Mill"));
}

#[test]
fn restart_on_partial_day_reports_capacity_delay() {
    let mut s = shop(40, 1, 3);
    // Tuesday forces a restart in both directions and is the only constraint.
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(1), 4 * H));
    let r = plan(&s).unwrap();
    // The lot restarts on Tuesday and books none of these hours.
    assert!(loads(&r).is_empty());
    let delay = r
        .actions
        .iter()
        .find(|a| a.action_type == ActionType::CapacityDelay)
        .expect("the restart at Mill must report a capacity delay");
    assert_eq!(delay.suggested_date, Some(day(3)));
    assert_eq!(delay.scheduled_date, Some(day(4)));
    assert_eq!(delay.reason, "Insufficient capacity at Mill.");
}

#[test]
fn row_219_existing_order_without_stored_hours_restarts() {
    let mut s = shop(20, 0, 7);
    let c = cap(&mut s);
    c.stored_operations.push(stored("W", day(3), 16 * H));
    c.existing_orders.push(ExistingOrder {
        id: key("job"),
        receipt_date: day(7),
        operations: vec![RemainingOperation {
            work_center_id: key("W"),
            remaining_s: 20 * H,
        }],
    });
    let r = plan(&s).unwrap();
    assert_eq!(
        r.capacity_loads
            .iter()
            .map(|l| (l.load_date, l.existing_s))
            .collect::<Vec<_>>(),
        [(day(1), 4 * H), (day(2), 16 * H), (day(3), 16 * H)]
    );
}

#[test]
fn capacity_03_existing_work_advances_component() {
    let mut s = shop(20, 1, 7);
    let mut b = SnapshotBuilder::default();
    let parent = b.item("product");
    let child = b.item("raw");
    let rev = b.bom(&parent);
    b.component(&rev, &child, 1);
    b.buy(&child, 0);
    let mut more = b.build();
    s.policies.push(more.policies.remove(1));
    s.sources.push(more.sources.remove(0));
    s.boms[0].components = more.boms.remove(0).components;
    cap(&mut s)
        .work_centers
        .insert(key("W"), center(16, 103680));
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(4), 20 * H));
    let r = plan(&s).unwrap();
    assert_eq!(
        loads(&r),
        [(1, "weld", day(3), 40320), (1, "weld", day(4), 31680)]
    );
    assert_eq!(r.requirements[1].need_date, day(3));
    assert_eq!(r.planned_orders[0].receipt_date, day(7));
    let fri = &r.capacity_loads[1];
    assert_eq!(
        (fri.capacity_s, fri.existing_s, fri.load_s),
        (103680, 72000, 103680)
    );
}
#[test]
fn capacity_04_weld_then_paint() {
    let mut s = shop(20, 1, 7);
    cap(&mut s)
        .work_centers
        .insert(key("P"), center(16, 16 * H));
    cap(&mut s)
        .routes
        .values_mut()
        .next()
        .unwrap()
        .push(op("paint", "P", 6));
    for shift in [0, 1] {
        let r = plan(&s).unwrap();
        assert_eq!(
            loads(&r),
            [
                (1, "paint", day(4 - shift), 6 * H),
                (1, "weld", day(3 - shift), 10 * H),
                (1, "weld", day(4 - shift), 10 * H)
            ]
        );
        assert_eq!(r.planned_orders[0].release_date, day(3 - shift));
        assert_eq!(dates(&r), [day(if shift == 0 { 7 } else { 4 })]);
        cap(&mut s)
            .stored_operations
            .push(stored("P", day(4), 16 * H));
    }
}
#[test]
fn capacity_05_one_station_per_lot() {
    for h in [16, 8] {
        let mut s = shop(h * 2, 1, 7);
        cap(&mut s)
            .work_centers
            .insert(key("W"), center(h, h * 2 * H));
        let r = plan(&s).unwrap();
        assert_dates(&r, &[(3, 3, 7)]);

        assert_eq!(
            loads(&r),
            [(1, "weld", day(3), h * H), (1, "weld", day(4), h * H)]
        );
    }
}
#[test]
fn capacity_06_limit_splits_day() {
    let mut s = shop(16, 1, 7);
    cap(&mut s).work_centers.insert(key("W"), center(16, 51840));
    let r = plan(&s).unwrap();
    assert_dates(&r, &[(3, 3, 7)]);

    assert_eq!(
        loads(&r),
        [(1, "weld", day(3), 5760), (1, "weld", day(4), 51840)]
    );
}
#[test]
fn capacity_08_closed_day_crosses_fence() {
    let mut s = shop(20, 1, 7);
    s.snapshot_date = day(3);
    s.policies[0].planning_time_fence_days = 2;
    cap(&mut s)
        .work_centers
        .get_mut(&key("W"))
        .unwrap()
        .dates
        .insert(
            day(5),
            CapacityDay {
                station_s: 8 * H,
                bucket_s: 8 * H,
            },
        );
    let r = plan(&s).unwrap();
    // The lot is late, so its hours on days 7 and 8 stay free for others.
    assert!(loads(&r).is_empty());
    assert_dates(&r, &[(3, 7, 9)]);
    assert!(r.actions.is_empty());
}
#[test]
fn capacity_10_five_splits_and_three_delays() {
    let s = shop(16, 5, 2);
    let r = plan(&s).unwrap();
    assert_dates(&r, &[(1, 1, 3), (1, 1, 4), (1, 1, 7), (0, 0, 1), (1, 1, 2)]);

    assert_eq!(dates(&r), [1, 2, 3, 4, 7].map(day));
    assert_eq!(
        loads(&r),
        // The late lots book no hours, but each one sees the other late lots.
        [0, 1]
            .into_iter()
            .zip(4..)
            .map(|(d, n)| (n, "weld", day(d), 16 * H))
            .collect::<Vec<_>>()
    );
    assert!(r.planned_orders.iter().all(|o| !o.past_due));
    assert_eq!(r.actions.len(), 3);
    for ((a, d), id) in r.actions.iter().zip([3, 4, 7]).zip(1..) {
        assert_eq!(
            a.target,
            mrp_core::ActionTarget::PlannedOrder(mrp_core::PlannedOrderId(id))
        );
        assert_eq!(a.action_type, ActionType::CapacityDelay);
        assert_eq!(
            (a.scheduled_date, a.suggested_date),
            (Some(day(d)), Some(day(2)))
        );
        assert!(a.reason.contains("Mill"));
    }
}
#[test]
fn capacity_11_cutoff_counts_no_other_work() {
    let mut s = shop(20, 3, 3);
    cap(&mut s).work_centers.insert(key("W"), center(16, 51840));
    let r = plan(&s).unwrap();
    assert_dates(&r, &[(1, 1, 7), (0, 0, 2), (1, 1, 3)]);

    assert_eq!(dates(&r), [day(2), day(3), day(7)]);
    assert_eq!(r.actions.len(), 1);
    let a = &r.actions[0];
    assert_eq!(a.action_type, ActionType::CapacityDelay);
    assert_eq!(
        a.target,
        mrp_core::ActionTarget::PlannedOrder(mrp_core::PlannedOrderId(1))
    );
    assert_eq!(
        (a.scheduled_date, a.suggested_date),
        (Some(day(7)), Some(day(3)))
    );
    assert_eq!(
        loads(&r),
        [
            (2, "weld", day(0), 40320),
            (2, "weld", day(1), 31680),
            (3, "weld", day(1), 20160),
            (3, "weld", day(2), 51840)
        ]
    );
    let mut b = SnapshotBuilder::default();
    let item = b.item("product");
    b.po(&item, 1, 3);
    b.po(&item, 2, 4);
    s.supplies = b.build().supplies;
    // Both purchases count toward the total.
    assert!(plan(&s).unwrap().planned_orders.is_empty());
}

#[test]
fn plan_row_limit_precedes_the_capacity_search_limit() {
    let mut s = shop(16, 2_000, 1);
    s.display_horizon_date = day(10);
    s.calc_horizon_date = day(10);
    s.max_plan_rows = Some(2);
    let error = plan(&s).unwrap_err();
    assert!(error.is_plan_row_limit_exceeded(), "{error}");
}

#[test]
fn plan_row_limit_allows_a_receipt_on_the_attainable_day_after_the_horizon() {
    let mut s = shop(12, 1, 0);
    s.display_horizon_date = day(11);
    s.calc_horizon_date = day(11);
    s.calendars[0].workday_mask = 127;
    let mut station = center(1, H);
    station.weekly = [station.weekly[0]; 7];
    cap(&mut s).work_centers.insert(key("W"), station);
    let mut b = SnapshotBuilder::default();
    let item = b.item("product");
    let receipt = b.po(&item, 1, 12);
    s.supplies = b.build().supplies;
    s.max_plan_rows = Some(1);

    let result = plan(&s).unwrap();
    assert_eq!(result.requirements.len(), 1);
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings[0].supply, receipt);
    assert_eq!(result.peggings[0].pegged_qty, Decimal::ONE);
}

#[expect(clippy::unwrap_used, reason = "the fixture rows exist")]
fn component_shop(
    sale: i32,
    per_unit: i32,
    horizon: i32,
    receipts: [(i32, i32); 2],
) -> (
    PlanningSnapshot,
    mrp_core::PoolNodeKey,
    [mrp_core::SupplyRef; 2],
) {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let part = b.item("part");
    let assembly = b.bom(&product);
    let fabrication = b.bom(&part);
    b.component(&assembly, &part, per_unit);
    b.make(&product, &assembly, 1);
    b.make(&part, &fabrication, 1);
    b.sale(&product, sale, 1);
    let receipts = receipts.map(|(qty, due)| b.po(&part, qty, due));
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(horizon);
    s.calendars[0].workday_mask = 31;
    let mut capacity = CapacityInput::default();
    // The fence puts the need of the part after the horizon.
    s.policies[0].planning_time_fence_days = u32::try_from(horizon + 1).unwrap();
    for (rev, name, opens) in [(assembly, "assemble", 0), (fabrication, "cut", horizon)] {
        let mut station = center(16, 16 * H);
        for d in 0..opens {
            station.dates.insert(day(d), CapacityDay::default());
        }
        capacity.work_centers.insert(key(name), station);
        capacity.routes.insert(rev, vec![op(name, name, 1)]);
    }
    s.capacity = Some(capacity);
    (s, part, receipts)
}

fn check_component_cutoff_after_horizon(combine_days: u32) -> Result<(), mrp_core::PlanError> {
    let (mut s, part, [on_time, late]) = component_shop(1, 17, 3, [(16, 4), (1, 7)]);
    s.policies[1].combine_days = combine_days;
    s.open_order_tolerance_days = 0;
    // The fence moves the release to D4. Netting still uses the earlier
    // material date, so the full 17 hours set the R6 limit at D7.
    let covered = plan(&s)?;
    assert_eq!(covered.planned_orders.len(), 1);
    assert!(covered.planned_orders[0].mrp_start_date < Some(day(4)));
    assert!(covered.peggings.iter().any(|p| p.supply == late));
    // Move the last unit outside the search and keep the first 16.
    s.supplies[1].fixed_receipt_date = Some(day(8));
    s.supplies[1].available_date = Some(day(8));
    let result = plan(&s)?;
    assert_eq!(result.planned_orders[0].release_date, day(4));
    assert_eq!(result.requirements[1].need_date, day(4));
    // All 17 would take until D7. After the D4 receipt, one hour on D3 suffices.
    assert_eq!(result.planned_orders.len(), 2);
    let lot = &result.planned_orders[1];
    assert_eq!(lot.node, part);
    assert_eq!(
        (lot.quantity, lot.release_date, lot.available_date),
        (Decimal::ONE, day(3), day(4))
    );
    assert!(
        result
            .peggings
            .iter()
            .any(|p| p.supply == on_time && p.pegged_qty == Decimal::from(16))
    );
    assert!(!result.peggings.iter().any(|p| p.supply == late));
    Ok(())
}

// A second product for the same part. Its fence is one day longer.
#[expect(clippy::unwrap_used, reason = "the fixture rows exist")]
fn add_product(s: &mut PlanningSnapshot, units: i32) {
    let other = |id: &ExtKey| key(&format!("{}-2", id.0));
    let mut policy = s.policies[0].clone();
    policy.item_id = other(&policy.item_id);
    policy.planning_time_fence_days += 1;
    let mut source = s.sources[0].clone();
    let revision = source.bom_revision_id.clone().unwrap();
    source.id = other(&source.id);
    source.item_id = other(&source.item_id);
    source.bom_id = source.bom_id.as_ref().map(other);
    source.bom_revision_id = Some(other(&revision));
    let mut bom = s.boms[0].clone();
    bom.id = other(&revision);
    bom.bom_id = other(&bom.bom_id);
    bom.components[0].bom_operation_line_id = other(&bom.components[0].bom_operation_line_id);
    let mut sale = s.demands[0].clone();
    sale.node.item_id = other(&sale.node.item_id);
    sale.demand = mrp_core::DemandRef::SalesOrderLine(key("second sale"));
    sale.quantity = units.into();
    s.policies.push(policy);
    s.sources.push(source);
    s.boms.push(bom);
    s.demands.push(sale);
    let route = cap(s).routes[&revision].clone();
    cap(s).routes.insert(other(&revision), route);
}

fn check_later_component_receipt(
    rule: LotSizingRule,
    combine_days: u32,
    second: i32,
) -> Result<(), mrp_core::PlanError> {
    let (mut s, part, receipts) = component_shop(16, 1, 2, [(8, 3), (second, 4)]);
    add_product(&mut s, 8);
    s.policies[1].combine_days = combine_days;
    s.policies[1].lot_sizing_rule = rule;
    s.policies[1].period_order_days = (rule == LotSizingRule::Poq).then_some(2);
    let r = plan(&s)?;
    // The D3 receipt leaves eight hours to make on D2. The second receipt
    // is on time for its own need even though the first lot is ready on D3.
    let needs: Vec<_> = r
        .requirements
        .iter()
        .filter(|row| row.node == part)
        .collect();
    assert_eq!(needs[0].need_date, day(3));
    assert_eq!(needs[1].need_date, day(4));
    assert_eq!(r.planned_orders.len(), 3);
    assert_eq!(r.planned_orders[2].node, part);
    assert_eq!(r.planned_orders[2].quantity, Decimal::from(16 - second));
    // The new lot is due first. Split the first receipt over the remaining needs.
    for (receipt, need, qty) in [
        (&receipts[0], needs[0], second),
        (&receipts[0], needs[1], 8 - second),
        (&receipts[1], needs[1], second),
    ] {
        let pegged: Decimal = r
            .pegs(need.id)
            .filter(|p| p.supply == *receipt)
            .map(|p| p.pegged_qty)
            .sum();
        assert_eq!(pegged, Decimal::from(qty));
    }
    Ok(())
}

#[test]
fn grouped_component_uses_its_own_on_time_receipt_after_horizon() -> Result<(), mrp_core::PlanError>
{
    check_later_component_receipt(LotSizingRule::L4l, 2, 8)
}

#[test]
fn poq_counts_each_on_time_receipt_after_horizon_once() -> Result<(), mrp_core::PlanError> {
    check_later_component_receipt(LotSizingRule::Poq, 0, 8)?;
    check_later_component_receipt(LotSizingRule::Poq, 0, 4)
}

#[test]
fn poq_refill_skips_counted_receipts_but_keeps_them_for_the_cutoff() {
    let (mut s, part, [first, _]) = component_shop(16, 1, 2, [(16, 3), (1, 4)]);
    s.open_order_tolerance_days = 0;
    add_product(&mut s, 8);
    let policy = &mut s.policies[1];
    policy.combine_days = 0;
    policy.lot_sizing_rule = LotSizingRule::Poq;
    policy.period_order_days = Some(5);
    policy.safety_stock_qty = 24.into();
    let r = plan(&s).unwrap();
    // Both receipts arrive by the first possible refill.
    let lots: Vec<_> = r
        .planned_orders
        .iter()
        .filter(|o| o.node == part)
        .map(|o| (o.quantity, o.available_date))
        .collect();
    assert_eq!(lots, [(7.into(), day(3)), (24.into(), day(4))]);
    let pegs: Vec<_> = r
        .peggings
        .iter()
        .filter(|p| p.supply == first)
        .map(|p| p.pegged_qty)
        .collect();
    assert!(pegs.is_empty());
}

#[test]
fn separate_component_cutoff_after_horizon() -> Result<(), mrp_core::PlanError> {
    check_component_cutoff_after_horizon(0)
}

#[test]
fn grouped_component_cutoff_after_horizon() -> Result<(), mrp_core::PlanError> {
    check_component_cutoff_after_horizon(1)
}

#[test]
fn capacity_14_a_full_station_does_not_select_the_vendor() {
    let mut s = shop(16, 1, 2);
    cap(&mut s)
        .stored_operations
        .extend([stored("W", day(0), 16 * H), stored("W", day(1), 8 * H)]);
    let r = plan(&s).unwrap();
    assert!(loads(&r).is_empty());
    assert_eq!(dates(&r), [day(3)]);
    let mut b = SnapshotBuilder::default();
    let item = b.item("product");
    b.buy(&item, 2);
    let mut vendor = b.build().sources.remove(0);
    vendor.priority = 2;
    s.sources.push(vendor);
    let r = plan(&s).unwrap();
    // The vendor could deliver on day 2. The item stays late, because the plan must not
    // depend on the hours of other work.
    assert_eq!(r.planned_orders[0].order_type, OrderType::Work);
    assert_eq!(dates(&r), [day(3)]);
    assert!(r.capacity_loads.iter().all(|l| l.existing_s == l.load_s));
    let mut s = shop(16, 1, 1);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(3);
    let mut b = SnapshotBuilder::default();
    let item = b.item("product");
    b.sale(&item, 1, 2);
    s.demands.extend(b.build().demands);
    let r = plan(&s).unwrap();
    assert_eq!(
        loads(&r),
        [(1, "weld", day(0), 16 * H), (2, "weld", day(1), 16 * H)]
    );
    // One lot size for the whole window, and each lot has the date of its own need.
    assert_eq!(r.planned_orders[1].split_index, 2);
    assert_eq!(dates(&r), [day(1), day(2)]);
}
#[test]
fn capacity_15_sale_before_refill() {
    for (first, second) in [("A", "B"), ("B", "A")] {
        let mut b = SnapshotBuilder::default();
        let mut input = CapacityInput::default();
        input.work_centers.insert(key("W"), center(16, 16 * H));
        for id in [first, second] {
            let node = b.item(id);
            let rev = b.bom(&node);
            b.make(&node, &rev, 1);
            input.routes.insert(rev, vec![op(id, "W", 16)]);
            if id == second {
                b.sale(&node, 1, 1);
            }
        }
        let mut s = b.build();
        s.capacity = Some(input);
        s.policies[0].safety_stock_qty = Decimal::ONE;
        let r = plan(&s).unwrap();
        let sale = r.planned_orders.iter().find(|o| o.node.item_id.0 == second);
        let sale = sale.unwrap();
        assert_eq!(loads(&r), [(sale.id.0, second, day(0), 16 * H)]);
        // The refill of today is late and gets the next free day.
        let refill = r.planned_orders.iter().find(|o| o.id != sale.id).unwrap();
        assert_eq!((refill.release_date, refill.receipt_date), (day(0), day(2)));
        s.policies.reverse();
        s.sources.reverse();
        s.boms.reverse();
        assert_eq!(r, plan(&s).unwrap());
    }
}
#[test]
fn capacity_16_unlimited_mixed_station_days() {
    let mut s = shop(10, 2, 2);
    let mut short = center(8, 0);
    short.unlimited = true;
    cap(&mut s).work_centers.insert(key("P"), short);
    cap(&mut s)
        .work_centers
        .get_mut(&key("W"))
        .unwrap()
        .unlimited = true;
    cap(&mut s)
        .routes
        .values_mut()
        .next()
        .unwrap()
        .push(op("paint", "P", 3));
    let r = plan(&s).unwrap();
    assert_eq!(
        loads(&r),
        [
            (1, "paint", day(1), 3 * H),
            (1, "weld", day(1), 10 * H),
            (2, "paint", day(1), 3 * H),
            (2, "weld", day(1), 10 * H)
        ]
    );
    assert!(r.capacity_loads.is_empty());
}
#[test]
fn capacity_17_reorder_after_horizon() {
    let mut s = shop(15, 0, 0);
    s.sources[0].max_order_qty = None;
    let p = &mut s.policies[0];
    p.planning_method = PlanningMethod::Rop;
    p.lot_sizing_rule = LotSizingRule::Foq;
    p.fixed_order_qty = Some(Decimal::TWO);
    p.reorder_point_qty = Some(Decimal::ONE);
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    cap(&mut s)
        .stored_operations
        .extend([stored("W", day(0), 16 * H), stored("W", day(1), 16 * H)]);
    let r = plan(&s).unwrap();
    assert_eq!(loads(&r), [(1, "weld", day(2), 16 * H)]);
    assert_eq!(dates(&r), [day(3)]);
    assert!(r.actions.is_empty());
    assert!(
        plan(&random::convert(s, &r, false))
            .unwrap()
            .planned_orders
            .is_empty()
    );
}
#[test]
fn capacity_existing_remaining_overload_and_overdue() {
    let mut s = shop(16, 1, 1);
    cap(&mut s).add_started_order(
        ExistingOrder {
            id: key("started"),
            receipt_date: day(1),
            operations: vec![RemainingOperation {
                work_center_id: key("W"),
                remaining_s: 2 * H,
            }],
        },
        vec![[(day(-2), 6 * H), (day(-1), 4 * H)].into()],
    );
    for (id, d, h) in [("overdue", 0, 8), ("later", 2, 16), ("early", 1, 16)] {
        cap(&mut s).existing_orders.push(ExistingOrder {
            id: key(id),
            receipt_date: day(d),
            operations: vec![RemainingOperation {
                work_center_id: key("W"),
                remaining_s: h * H,
            }],
        });
    }
    let r = plan(&s).unwrap();
    assert_eq!(
        r.capacity_loads
            .iter()
            .map(|l| (l.load_date, l.existing_s, l.load_s))
            .collect::<Vec<_>>(),
        [
            (day(0), 18 * H, 18 * H),
            (day(1), 16 * H, 16 * H),
            // The new lot is late and books nothing.
            (day(2), 8 * H, 8 * H)
        ]
    );
    cap(&mut s).existing_orders.reverse();
    assert_eq!(plan(&s).unwrap(), r);
}

#[test]
#[ignore = "Release timing for a large synthetic plan"]
fn capacity_timing() {
    // Keep the station count fixed so the full prefix grows from 625
    // to 3,125 working days. Each demand stays below the split limit.
    for per_group in [1000, 5000] {
        let mut s = shop(1, 0, 0);
        s.calc_horizon_date = day(2700);
        cap(&mut s)
            .work_centers
            .insert(key("W"), center(16, 16 * H * 10));
        let mut b = SnapshotBuilder::default();
        let item = b.item("product");
        for i in 0..100 {
            b.sale(&item, per_group, i);
        }
        s.demands = b.build().demands;
        let mut input = s.capacity.take();
        for enabled in [false, true] {
            if enabled {
                s.capacity = input.take();
            }
            let start = std::time::Instant::now();
            let r = plan(&s).unwrap();
            eprintln!(
                "capacity {enabled}, {} lots in {:?}",
                r.planned_orders.len(),
                start.elapsed()
            );
            let count = usize::try_from(per_group * 100).unwrap();
            assert_eq!(r.planned_orders.len(), count);
            if enabled {
                assert_eq!(r.planned_order_loads.len(), count);
                assert_eq!(r.capacity_loads.len(), count / 160);
                assert!(r.capacity_loads.iter().all(|row| row.load_s == 160 * H));
            }
        }
    }
}

#[test]
fn capacity_18_weekly_limit_and_unlimited_closure() {
    let mut s = shop(1, 1, 1);
    let wc = cap(&mut s).work_centers.get_mut(&key("W")).unwrap();
    wc.weekly.fill(CapacityDay::default());
    wc.dates.insert(
        day(0),
        CapacityDay {
            station_s: H,
            bucket_s: H,
        },
    );
    assert!(
        mrp_core::validate(&s)
            .unwrap_err()
            .to_string()
            .contains("Mill")
    );
    cap(&mut s)
        .work_centers
        .get_mut(&key("W"))
        .unwrap()
        .unlimited = true;
    assert_eq!(loads(&plan(&s).unwrap()), [(1, "weld", day(0), H)]);
    cap(&mut s)
        .work_centers
        .get_mut(&key("W"))
        .unwrap()
        .dates
        .clear();
    assert!(plan(&s).unwrap_err().to_string().contains("Mill"));
}

#[test]
fn capacity_invalid_calendar_or_duplicate_operation() {
    let mut s = shop(1, 1, 1);
    let route = cap(&mut s).routes.values_mut().next().unwrap();
    route.push(route[0].clone());
    assert!(plan(&s).is_err());
    cap(&mut s).routes.values_mut().next().unwrap().pop();
    cap(&mut s).work_centers.get_mut(&key("W")).unwrap().weekly[0].bucket_s = -1;
    assert!(plan(&s).is_err());
    s.capacity = None;
    assert!(plan(&s).is_ok());
}

#[test]
fn review_1_insufficient_hours_reconstruct_the_whole_order() {
    for receipt in [0, 1] {
        let mut s = shop(6, 1, 1);
        let c = cap(&mut s);
        c.work_centers.insert(key("P"), center(16, 16 * H));
        c.add_started_order(
            ExistingOrder {
                id: key("started"),
                receipt_date: day(receipt),
                operations: vec![
                    RemainingOperation {
                        work_center_id: key("P"),
                        remaining_s: 2 * H,
                    },
                    RemainingOperation {
                        work_center_id: key("W"),
                        remaining_s: 12 * H,
                    },
                ],
            },
            vec![[(day(4), 3 * H)].into(), [(day(0), 10 * H)].into()],
        );
        let r = plan(&s).unwrap();
        assert_eq!(dates(&r), [day(2)], "receipt {receipt}");
        assert_eq!(
            r.capacity_loads
                .iter()
                .map(|l| (l.work_center_id.0.as_str(), l.load_date, l.existing_s))
                .collect::<Vec<_>>(),
            [("P", day(0), 2 * H), ("W", day(0), 12 * H)]
        );
    }
}

// A pump of one station day needs a motor of one station day on the same station.
fn chain(need: i32) -> (PlanningSnapshot, mrp_core::PoolNodeKey) {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    let other = b.item("other");
    let revisions = [&pump, &motor, &other].map(|item| {
        let revision = b.bom(item);
        b.make(item, &revision, 1);
        revision
    });
    b.component(&revisions[0], &motor, 1);
    b.sale(&pump, 1, need);
    let mut s = b.build();
    s.calendars[0].workday_mask = 127;
    let mut c = CapacityInput::default();
    let mut station = center(16, 16 * H);
    station.weekly = [station.weekly[0]; 7];
    c.work_centers.insert(key("W"), station);
    for (revision, name) in revisions.iter().zip(["pump", "motor", "other"]) {
        c.routes.insert(revision.clone(), vec![op(name, "W", 16)]);
    }
    s.capacity = Some(c);
    (s, other)
}

#[test]
fn row_264_past_due_lots_leave_their_hours_to_other_lots() {
    let (s, other) = chain(-1);
    let r = plan(&s).unwrap();
    assert_eq!(r.planned_orders.len(), 2);
    for lot in &r.planned_orders {
        assert!(lot.past_due);
        assert_eq!((lot.release_date, lot.receipt_date), (day(0), day(1)));
    }
    // Each lot expects the first free day, but the station still has all its hours.
    assert!(r.planned_order_loads.is_empty());
    assert!(r.capacity_loads.is_empty());

    let mut b = SnapshotBuilder::default();
    b.sale(&other, 1, 1);
    let mut s = s;
    let mut sale = b.build().demands.remove(0);
    sale.demand = mrp_core::DemandRef::SalesOrderLine(key("other sale"));
    s.demands.push(sale);
    let r = plan(&s).unwrap();
    let lot = r.planned_orders_for_node(&other).next().unwrap();
    assert!(!lot.past_due);
    assert_eq!((lot.release_date, lot.receipt_date), (day(0), day(1)));
    let loads = &r.capacity_loads;
    assert_eq!(loads.len(), 1);
    assert_eq!((loads[0].load_date, loads[0].load_s), (day(0), 16 * H));
}

#[test]
fn row_266_past_due_lots_are_released_today_beside_existing_orders() {
    let (mut s, _) = chain(-1);
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(0), 16 * H));
    let r = plan(&s).unwrap();
    // The hours come after the existing work. The motor is still due today.
    for lot in &r.planned_orders {
        assert!(lot.past_due);
        assert_eq!((lot.release_date, lot.receipt_date), (day(0), day(2)));
    }
}

#[test]
fn row_265_a_lot_that_finds_no_hours_books_none() {
    let (mut s, _) = chain(2);
    // Existing work takes the hours that the chain needs.
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(1), 16 * H));
    let r = plan(&s).unwrap();
    let dates: Vec<_> = r
        .planned_orders
        .iter()
        .map(|lot| (lot.past_due, lot.release_date, lot.receipt_date))
        .collect();
    // The pump takes the free day before its need. The motor is then past due.
    assert_eq!(dates, [(false, day(0), day(1)), (true, day(0), day(3))]);
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(0), 16 * H));
    let r = plan(&s).unwrap();
    let pump = &r.planned_orders[0];
    assert!(!pump.past_due);
    assert_eq!(pump.required_release_date, day(1));
    // The pump keeps the release that it would have alone, and so the need of its motor.
    assert_eq!((pump.release_date, pump.receipt_date), (day(1), day(3)));
    let motor = &r.planned_orders[1];
    assert_eq!((motor.past_due, motor.release_date), (false, day(0)));
    assert_eq!(r.requirements[1].need_date, day(1));
    let hours: Vec<_> = r.capacity_loads.iter().map(|l| l.load_date).collect();
    assert_eq!(hours, [day(0), day(1)]);
    assert!(r.planned_order_loads.is_empty());
}

#[test]
fn row_271_a_late_lot_counts_all_lots_with_hours() {
    let mut b = SnapshotBuilder::default();
    let product = b.item("product");
    let other = b.item("other");
    let revisions = [&product, &other].map(|item| {
        let revision = b.bom(item);
        b.make(item, &revision, 1);
        revision
    });
    b.sale(&product, 4, 1);
    // The stock covers the first need, so the other lot is planned first.
    b.sale(&other, 1, 0);
    b.free_stock(&other, 1);
    b.sale(&other, 1, 2);
    let mut s = b.build();
    s.calendars[0].workday_mask = 127;
    let source = &mut s.sources[0];
    source.max_order_qty = Some(3.into());
    source.lead_time_fixed_days = Some(Decimal::ZERO);
    source.lead_time_per_unit_days = Some(Decimal::ONE);
    let mut station = center(8, 8 * H);
    station.weekly = [station.weekly[0]; 7];
    let mut c = CapacityInput::default();
    c.work_centers.insert(key("W"), station);
    for (revision, name) in revisions.iter().zip(["product", "other"]) {
        let mut step = op(name, "W", 8);
        // One unit takes one day.
        step.setup_s = Decimal::ZERO;
        step.run_rate = Decimal::new(125, 3);
        c.routes.insert(revision.clone(), vec![step]);
    }
    s.capacity = Some(c);
    let r = plan(&s).unwrap();
    let lots: Vec<_> = r
        .planned_orders_for_node(&product)
        .map(|lot| {
            (
                lot.past_due,
                lot.quantity,
                lot.release_date,
                lot.receipt_date,
            )
        })
        .collect();
    // The small lot has day 0 and the other item has day 1. The large lot follows them.
    assert_eq!(
        lots,
        [
            (true, 3.into(), day(0), day(5)),
            (false, 1.into(), day(0), day(1)),
        ]
    );
    let days = |quantity: i32| -> Vec<_> {
        let mut lots = r.planned_orders_for_node(&product);
        let lot = lots.find(|lot| lot.quantity == quantity.into()).unwrap();
        let loads = r.planned_order_loads.iter();
        loads
            .filter(|row| row.planned_order_id == lot.id)
            .map(|row| row.load_date)
            .collect()
    };
    assert!(days(3).is_empty());
    assert_eq!(days(1), [day(0)]);
}

#[test]
fn review_2_unused_legacy_forward_dates() {
    let mut s = shop(1, 1, 1);
    s.sources[0].lead_time_days = 3;
    s.calendars[0].exceptions = (3..369).map(|d| (day(d), false)).collect();
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(0), 16 * H));
    let r = plan(&s).unwrap();
    let o = &r.planned_orders[0];
    assert_eq!(
        (
            o.required_release_date,
            o.release_date,
            o.receipt_date,
            o.available_date
        ),
        // Without the existing work, the lot could start today. The lead time does not count.
        (day(0), day(0), day(2), day(2))
    );
    assert!(!o.past_due);
    assert!(r.planned_order_loads.is_empty());
}

#[test]
fn review_4_retired_center_keeps_frozen_work() {
    let mut s = shop(1, 0, 0);
    cap(&mut s).work_centers.insert(key("old"), center(0, 0));
    cap(&mut s)
        .stored_operations
        .push(stored("old", day(0), 10 * H));
    let r = plan(&s).unwrap();
    let l = &r.capacity_loads[0];
    assert_eq!(
        (l.load_date, l.capacity_s, l.existing_s, l.load_s),
        (day(0), 0, 10 * H, 10 * H)
    );
    cap(&mut s).work_centers.remove(&key("old"));
    assert!(plan(&s).is_err());
}

#[test]
fn review_5_zero_bucket_is_not_contention() {
    let mut s = shop(1, 1, 0);
    let c = cap(&mut s);
    for id in ["prep", "X"] {
        let mut wc = center(16, 16 * H);
        wc.number = id.into();
        c.work_centers.insert(key(id), wc);
    }
    c.work_centers.get_mut(&key("W")).unwrap().dates.insert(
        day(1),
        CapacityDay {
            station_s: 1,
            bucket_s: 0,
        },
    );
    let route = c.routes.values_mut().next().unwrap();
    route.insert(0, op("setup", "prep", 16));
    route.push(op("finish", "X", 1));
    c.stored_operations
        .extend([stored("X", day(2), 16 * H), stored("W", day(0), 16 * H)]);
    let r = plan(&s).unwrap();
    let delay = r
        .actions
        .iter()
        .find(|a| a.action_type == ActionType::CapacityDelay)
        .unwrap();
    assert!(
        delay.reason.contains("X") && !delay.reason.contains("Mill"),
        "{}",
        delay.reason
    );
    cap(&mut s).stored_operations.pop();
    assert_eq!(plan(&s).unwrap().actions, r.actions);
}

#[test]
#[ignore = "release comparison of 10,000 lots with and without long closures"]
fn review_6_skip_shutdown_in_both_directions() {
    for backward in [false, true] {
        let mut times = Vec::new();
        for length in [0, 900] {
            let mut s = shop(1, 10_000, if backward { 910 } else { 0 });
            s.calc_horizon_date = day(920);
            let mut wc = center(16, 10_000 * H);
            let start = if backward { 910 - length } else { 0 };
            wc.dates = (start..start + length)
                .map(|d| (day(d), CapacityDay::default()))
                .collect();
            cap(&mut s).work_centers.insert(key("W"), wc);
            let start = std::time::Instant::now();
            let r = plan(&s).unwrap();
            times.push(start.elapsed());
            assert_eq!(r.planned_orders.len(), 10000);
            let d = if backward {
                if length == 0 { 907 } else { 9 }
            } else {
                length
            };
            assert!(
                r.planned_order_loads
                    .iter()
                    .all(|row| row.load_date == day(d))
            );
        }
        eprintln!("backward {backward} open and 900 closed days {times:?}");
        assert!(times[1] < times[0] * 5, "backward {backward} {times:?}");
    }
}

#[test]
fn weekly_period_counts_only_the_rest_of_the_first_week() -> Result<(), PlanError> {
    let mut s = shop(8, 3, 4);
    s.snapshot_date = day(2);
    cap(&mut s).period_days = 7;
    cap(&mut s)
        .stored_operations
        .push(stored("W", day(3), 16 * H));
    let r = plan(&s)?;
    assert_eq!(r.capacity_loads.len(), 1);
    let row = &r.capacity_loads[0];
    assert_eq!(
        (row.load_date, row.capacity_s, row.existing_s, row.load_s),
        (day(2), 48 * H, 16 * H, 40 * H)
    );
    assert_eq!(r.planned_order_loads.len(), 3);
    assert!(r.planned_order_loads.iter().all(|l| l.load_date == day(3)));
    for days in [0, 2, 6, 8] {
        cap(&mut s).period_days = days;
        assert!(plan(&s).is_err());
    }
    Ok(())
}

#[test]
fn distant_purchase_restores_stock_before_a_fenced_lot() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("product");
    b.buy(&item, 0);
    b.free_stock(&item, 4);
    b.sale(&item, 4, 4);
    b.po(&item, 4, 6);
    let mut s = b.build();
    s.capacity = Some(CapacityInput::default());
    s.calc_horizon_date = day(5);
    s.display_horizon_date = day(5);
    s.policies[0].safety_stock_qty = 4.into();
    for (fence, tolerance) in [(7, 0), (0, 2)] {
        s.policies[0].planning_time_fence_days = fence;
        s.open_order_tolerance_days = tolerance;
        assert!(plan(&s)?.planned_orders.is_empty());
    }
    Ok(())
}
