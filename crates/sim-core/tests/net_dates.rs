//! Daily, undisturbed plans with two independent pairs of dates.
use mrp_core::{CombineStart, Netting, plan};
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
    for plant in [case_a(), case_b(), case_c(), case_d(), group()] {
        for combine_start in [CombineStart::FirstNeed, CombineStart::Fixed] {
            let mut input = plant.inputs()?;
            input.inputs.snapshot.netting = Netting::MrpDates { combine_start };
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
                assert!(snapshot.history.is_none());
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
            if mrp + scheduled + excess + changes.len() > 0 {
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
