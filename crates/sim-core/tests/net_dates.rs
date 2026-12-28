//! Daily, undisturbed plans with two independent pairs of dates.
use mrp_core::{CombineStart, plan};
use rust_decimal::Decimal;
use sim_core::fixture::{
    changes::all_changes,
    dated::compare,
    follow::follow,
    plant::{PlantSpec, case_a, case_b, case_c, case_d},
};
/// One group with two sales and one lot for each day.
fn group() -> PlantSpec {
    let mut plant = PlantSpec::new("group", 16);
    plant.combine_days = 7;
    plant.station("machine", "main");
    plant.buy("wire", "main", 3);
    plant.make("pump", "main", 1, &[("machine", 8)], &[("wire", 2, 0)]);
    plant.sale("pump", 1, 10);
    plant.sale("pump", 1, 13);
    plant
}

#[test]
fn daily_release_week() -> Result<(), Box<dyn std::error::Error>> {
    let mut failures = Vec::new();
    let mut separate = case_c();
    separate.combine_days = 0;
    for plant in [case_a(), case_b(), case_c(), case_d(), separate, group()] {
        for combine_start in [CombineStart::FirstNeed, CombineStart::Fixed] {
            let mut input = plant.inputs()?;
            input.inputs.snapshot.combine_start = combine_start;
            let p = &mut input.settings.policies[0];
            p.replan_days = 1;
            p.schedule_days = Some(1);
            p.release_days = Some(7);
            let run = follow(&input, &plant.sale_names())?;
            assert_eq!(run.inputs.len(), run.days.len());
            assert!(!run.days.is_empty());
            let mut previous = None;
            let mut pools = 0;
            let mut excess = 0;
            let mut mrp = 0;
            let mut scheduled = 0;
            let mut first = None;
            for (snapshot, day) in run.inputs.iter().zip(&run.days) {
                let result = plan(snapshot)?;
                assert!(
                    result
                        .planned_orders
                        .iter()
                        .all(|o| o.mrp_due_date.is_some() && o.mrp_start_date.is_some())
                );
                assert!(snapshot.supplies.iter().all(|s| s.mrp_dates.is_some()));
                let mut bad = None;
                for node in result
                    .planned_orders
                    .iter()
                    .map(|o| &o.node)
                    .chain(result.requirements.iter().map(|n| &n.node))
                    .chain(snapshot.supplies.iter().map(|s| &s.node))
                    .chain(snapshot.opening_stock.iter().map(|s| &s.node))
                    .collect::<std::collections::BTreeSet<_>>()
                {
                    pools += 1;
                    let needs: Decimal = result
                        .requirements
                        .iter()
                        .filter(|r| &r.node == node)
                        .map(|r| r.required_qty)
                        .sum();
                    let stock: Decimal = snapshot
                        .opening_stock
                        .iter()
                        .filter(|s| &s.node == node)
                        .map(|s| s.free_qty)
                        .sum();
                    let open: Decimal = snapshot
                        .supplies
                        .iter()
                        .filter(|s| &s.node == node)
                        .map(|s| s.remaining_qty)
                        .sum();
                    let floor: Decimal = snapshot
                        .policies
                        .iter()
                        .filter(|p| {
                            p.item_id == node.item_id
                                && p.site_location_id == node.site_location_id
                                && node.demand_pool_id == snapshot.common_pool_id
                        })
                        .map(|p| p.safety_stock_qty)
                        .sum();
                    let new: Decimal = result
                        .planned_orders
                        .iter()
                        .filter(|o| &o.node == node)
                        .map(|o| o.quantity)
                        .sum();
                    if new > (needs + floor - stock - open).max(Decimal::ZERO) {
                        excess += 1;
                        bad = Some(node.clone());
                    }
                }
                let current = (snapshot, &result);
                let diff = compare(
                    previous.as_ref().map(|(s, r)| (*s, r)).unwrap_or(current),
                    current,
                    &day.progress,
                    bad.as_ref(),
                )?;
                mrp += diff.mrp;
                assert_eq!((diff.mrp, diff.changed[1]), (0, 0), "{}", diff.table);
                scheduled += diff.scheduled;
                if !diff.table.is_empty() && first.is_none() {
                    first = Some(diff.table);
                }
                previous = Some((snapshot, result));
            }
            let changes = all_changes(&run.days);
            println!(
                "{} {combine_start:?} plans={} pools={pools} mrp={mrp} scheduled={scheduled} changes={} excess={excess}",
                plant.name,
                run.days.len(),
                changes.len()
            );
            if mrp + excess > 0 {
                failures.push(format!(
                    "{} {combine_start:?} {:?}\n{}",
                    plant.name,
                    changes.first(),
                    first.unwrap_or_default()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
fn pump_waits_for_its_motor_purchase() -> Result<(), mrp_core::PlanError> {
    use mrp_core::{
        ActionTarget, ActionType, CapacityDay, CapacityInput, CapacityOperation, ExtKey, MrpDates,
        WorkCenterCapacity,
        fixture::{SnapshotBuilder, day},
    };
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    let bom = b.bom(&pump);
    b.component(&bom, &motor, 1);
    b.make(&pump, &bom, 1);
    b.buy(&motor, 1);
    b.sale(&pump, 8, 10);
    let job = b.work_order(&pump, 8, 4, 5, Some(1));
    b.work_order_input(&job, &motor, 8, 4);
    b.po(&motor, 8, 9);
    let mut s = b.build();
    let mut c = CapacityInput::default();
    let center = ExtKey("mill".into());
    c.work_centers.insert(
        center.clone(),
        WorkCenterCapacity {
            number: "mill".into(),
            unlimited: false,
            weekly: [CapacityDay {
                station_s: 28800,
                bucket_s: 28800,
            }; 7],
            dates: Default::default(),
        },
    );
    c.routes.insert(
        s.boms[0].id.clone(),
        vec![CapacityOperation {
            bom_operation_id: ExtKey("op".into()),
            work_center_id: center,
            setup_s: Decimal::ZERO,
            run_rate: Decimal::ONE,
        }],
    );
    s.capacity = Some(c);
    s.supplies[0].bom_id = s.sources[0].bom_id.clone();
    for mode in [CombineStart::FirstNeed, CombineStart::Fixed] {
        s.combine_start = mode;
        {
            s.supplies[0].mrp_dates = Some(MrpDates {
                start: day(9),
                due: day(10),
            });
            s.supplies[1].mrp_dates = Some(MrpDates {
                start: day(8),
                due: day(9),
            });
            s.demands
                .iter_mut()
                .filter(|d| d.node == motor)
                .for_each(|d| d.need_date = day(9));
        }
        let r = plan(&s)?;
        let target = ActionTarget::PurchaseOrderLine(s.supplies[1].id.clone());
        let actions: Vec<_> = r
            .actions
            .iter()
            .filter(|a| a.target == target)
            .map(|a| (a.action_type, a.scheduled_date, a.suggested_date))
            .collect();
        println!("{mode:?} lots={} {actions:?}", r.planned_orders.len());
        assert!(r.planned_orders.is_empty());
        assert_eq!(
            actions,
            [(ActionType::RescheduleIn, Some(day(9)), Some(day(4)))]
        );
    }
    Ok(())
}

#[test]
fn equal_parents_with_one_part_in_stock() -> Result<(), Box<dyn std::error::Error>> {
    let mut p = PlantSpec::new("two pumps", 12);
    p.station("bench", "main");
    p.buy("steel", "main", 1);
    p.goods[0].stock = 1;
    p.make("pump", "main", 1, &[("bench", 8)], &[("steel", 2, 0)]);
    p.sale("pump", 2, 10);
    for mode in [CombineStart::FirstNeed, CombineStart::Fixed] {
        let mut input = p.inputs()?;
        input.inputs.snapshot.combine_start = mode;
        input.inputs.snapshot.sources[0].max_order_qty = Some(Decimal::TWO);
        let policy = &mut input.settings.policies[0];
        policy.replan_days = 1;
        policy.schedule_days = Some(1);
        policy.release_days = Some(7);
        let run = follow(&input, &p.sale_names())?;
        let changes = all_changes(&run.days);
        println!(
            "{mode:?} changes={} ship={:?}",
            changes.len(),
            run.world.sales()[0].shipped_at
        );
        assert_eq!(
            run.world.sales()[0].shipped_at,
            Some(sim_core::fixture::midnight(10))
        );
        assert!(!late_work(&run));
        let mut moved = Vec::new();
        for [a, b] in run.inputs.array_windows() {
            let i = usize::try_from((b.snapshot_date - run.inputs[0].snapshot_date).num_days())?;
            let diff = compare((a, &plan(a)?), (b, &plan(b)?), &run.days[i].progress, None)?;
            assert_eq!((diff.mrp, diff.changed[1]), (0, 0), "{}", diff.table);
            if diff.scheduled > 0 {
                println!("{}", diff.table);
                moved.push((i, diff.scheduled));
            }
        }
        assert!(moved.is_empty());
        assert!(changes.is_empty());
    }
    Ok(())
}

#[test]
fn three_equal_lots_over_two_levels() -> Result<(), Box<dyn std::error::Error>> {
    let mut p = PlantSpec::new("three", 16);
    p.station("bench", "main");
    p.station("mill", "main");
    p.buy("steel", "main", 1);
    p.goods[0].stock = 1;
    p.make("motor", "main", 1, &[("mill", 8)], &[("steel", 2, 0)]);
    p.make("pump", "main", 1, &[("bench", 8)], &[("motor", 1, 0)]);
    p.sale("pump", 3, 13);
    let mut input = p.inputs()?;
    input.inputs.snapshot.combine_start = CombineStart::Fixed;
    input.inputs.snapshot.sources[0].max_order_qty = Some(Decimal::TWO);
    input.settings.policies[0].release_days = Some(7);
    let run = follow(&input, &p.sale_names())?;
    let r = plan(&run.inputs[0])?;
    for source in &run.inputs[0].sources[1..] {
        let starts: Vec<_> = r
            .planned_orders
            .iter()
            .filter(|o| o.item_source_id == source.id)
            .map(|o| o.release_date)
            .collect();
        assert_eq!(starts.len(), 3);
        assert!(starts.is_sorted(), "{starts:?}");
    }
    for (pair, day) in run.inputs.windows(2).zip(run.days.iter().skip(1)) {
        let diff = compare(
            (&pair[0], &plan(&pair[0])?),
            (&pair[1], &plan(&pair[1])?),
            &day.progress,
            None,
        )?;
        assert_eq!(diff.mrp, 0, "{}", diff.table);
    }
    Ok(())
}

// January dates from the two steel pools. The existing order can arrive
// earlier but has a later material date than the first need.
#[test]
fn plants_16_and_21_use_the_open_order_within_tolerance() -> Result<(), mrp_core::PlanError> {
    use mrp_core::{
        MrpDates,
        fixture::{SnapshotBuilder, day},
    };
    for (today, lead, early, qty, later, open, arrival) in
        [(11, 2, 14, 8, 15, 12, 12), (9, 3, 12, 6, 13, 18, 11)]
    {
        let mut b = SnapshotBuilder::default();
        let x = b.item("steel");
        b.buy(&x, lead);
        b.sale(&x, qty, early - today);
        b.sale(&x, open, later - today);
        b.po(&x, open, arrival - today);
        let mut s = b.build();
        s.combine_start = CombineStart::Fixed;
        s.supplies[0].mrp_dates = Some(MrpDates {
            start: day(later - today - i32::try_from(lead).unwrap_or_default()),
            due: day(later - today),
        });
        let r = plan(&s)?;
        assert_eq!(r.planned_orders.len(), 1);
        assert_eq!(r.planned_orders[0].quantity, Decimal::from(qty));
        assert_eq!(r.planned_orders[0].mrp_due_date, Some(day(later - today)));
    }
    Ok(())
}

fn late_work(run: &sim_core::fixture::follow::Followed) -> bool {
    run.inputs.iter().any(|s| {
        s.supplies.iter().any(|o| {
            o.supply_type == mrp_core::SupplyType::WorkOrder
                && o.fixed_receipt_date
                    .is_some_and(|end| end <= s.snapshot_date)
        })
    })
}
