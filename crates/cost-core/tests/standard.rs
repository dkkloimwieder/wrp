//! Values of the standard cost.

mod common;

use common::{Catalog, assert_cost, dec, key, node};
use cost_core::{Cost, CostErrors, StandardCosts, standard_costs};
use mrp_core::{DemandOccurrence, DemandRef, fixture::day};

/// One item with parts for 40, one hour of setup and 10 units per hour.
fn row_15(yield_pct: &'static str) -> Result<StandardCosts, CostErrors> {
    let mut c = Catalog::default();
    let part = c.part("part", "20");
    let item = c.plan.item("item");
    c.rate("W", "30", "50");
    let bom = c.bom(&item, &[(&part, "2")]);
    c.operation(&bom, "W", "1", "10");
    let source = c.make(&item, &bom, "10");
    c.change(&source, move |s| s.operation_yields = vec![dec(yield_pct)]);
    c.costs()
}

#[test]
fn row_15_setup_and_run_time_use_the_hourly_rates() -> Result<(), CostErrors> {
    let costs = row_15("100")?;
    let item = Catalog::default().plan.item("item");
    let cost = costs.standard(&node(&item));
    // The numbers divide exactly, so not even the unrounded cost can differ.
    assert_eq!(
        cost,
        Some(Cost {
            material: dec("40"),
            labor: dec("6"),
            overhead: dec("10")
        })
    );
    assert_eq!(cost.and_then(Cost::total), Some(dec("56")));
    Ok(())
}

#[test]
fn row_16_yield_divides_all_three_values() -> Result<(), CostErrors> {
    let item = Catalog::default().plan.item("item");
    assert_cost(&row_15("80")?, &item, ["50", "7.5", "12.5"]);
    Ok(())
}

#[test]
fn row_17_lower_labor_and_overhead_stay_in_their_columns() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let part = c.part("part", "5");
    let [low, middle, top] = ["low", "middle", "top"].map(|n| c.plan.item(n));
    for (item, component, quantity) in [
        (&low, &part, "4"),
        (&middle, &low, "2"),
        (&top, &middle, "3"),
    ] {
        let bom = c.bom(item, &[(component, quantity)]);
        c.operation(&bom, "W", "1", "10");
        c.make(item, &bom, "10");
    }
    let costs = c.costs()?;
    // Every level adds 6 for labor and 10 for overhead.
    assert_cost(&costs, &low, ["20", "6", "10"]);
    assert_cost(&costs, &middle, ["40", "18", "30"]);
    assert_cost(&costs, &top, ["120", "60", "100"]);
    Ok(())
}

#[test]
fn row_18_units_convert_as_in_mrp() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W", "0", "0");
    let part = c.part("part", "0.5");
    let item = c.plan.item("item");
    // Three cases of 12 pieces for one stock unit of 4 base units.
    let bom = c.bom(&item, &[(&part, "3")]);
    c.operation(&bom, "W", "0", "1");
    let source = c.make(&item, &bom, "1");
    c.change(&source, |s| s.parent_stock_rate = Some(dec("4")));
    let (mut snapshot, input) = c.finish();
    snapshot.boms[0].components[0].comp_rate = dec("12");
    let costs = standard_costs(&snapshot, &input)?;
    assert_cost(&costs, &item, ["4.5", "0", "0"]);
    assert_eq!(costs.by_source[&source].parts[0].quantity, dec("9"));

    // MRP asks for the same quantity: 9 for each of 10 units.
    snapshot.calc_horizon_date = snapshot.display_horizon_date;
    let need = DemandOccurrence {
        durable_key: String::new(),
        demand: DemandRef::SalesOrderLine(key("sale")),
        need_date: day(30),
        quantity: dec("10"),
        fulfilled_qty: dec("0"),
        priority: 100,
        enables_supply: None,
        parent: None,
        bom_operation_line_id: None,
        node: item,
    };
    snapshot.demands.push(need);
    let bought: Vec<_> = mrp_core::plan(&snapshot)
        .into_iter()
        .flat_map(|plan| plan.planned_orders)
        .filter(|order| order.node == part)
        .map(|order| order.quantity)
        .collect();
    assert_eq!(bought, [dec("90")]);
    Ok(())
}

#[test]
fn row_19_a_transfer_takes_the_cost_of_the_sending_site() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let part = c.part("part", "20");
    let item = c.plan.item("item");
    let bom = c.bom(&item, &[(&part, "2")]);
    c.operation(&bom, "W", "1", "10");
    c.make(&item, &bom, "10");
    let calendar = c.plan.calendar(127);
    let [second, third] = [c.plan.site(&calendar), c.plan.site(&calendar)];
    let there = c.plan.item_at("item", &second);
    let last = c.plan.item_at("item", &third);
    c.plan.transfer(&last, &second, 1);
    c.plan.transfer(&there, &item.site_location_id, 1);
    let costs = c.costs()?;
    for place in [&item, &there, &last] {
        assert_cost(&costs, place, ["40", "6", "10"]);
    }
    Ok(())
}

#[test]
fn row_20_each_work_center_uses_its_own_rates() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W1", "30", "50");
    c.rate("W2", "27", "46");
    let part = c.part("part", "1");
    let mut items = Vec::new();
    for center in ["W1", "W2"] {
        let item = c.plan.item(center);
        let bom = c.bom(&item, &[(&part, "1")]);
        c.operation(&bom, center, "0.5", "20");
        c.make(&item, &bom, "10");
        items.push(item);
    }
    let costs = c.costs()?;
    assert_cost(&costs, &items[0], ["1", "3", "5"]);
    assert_cost(&costs, &items[1], ["1", "2.7", "4.6"]);
    Ok(())
}

/// The numbers of the two-level example in the work plan, section 7.2.
#[test]
fn plan_example_matches_the_hand_calculation() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let p = c.part("P", "4");
    let [a, b] = ["A", "B"].map(|n| c.plan.item(n));
    let bom_a = c.bom(&a, &[(&p, "2")]);
    c.operation(&bom_a, "W", "0.5", "20");
    let source_a = c.make(&a, &bom_a, "10");
    c.change(&source_a, |s| s.operation_yields = vec![dec("95")]);
    let bom_1 = c.bom(&b, &[(&a, "1"), (&p, "3")]);
    c.operation(&bom_1, "W", "1", "10");
    let first = c.make(&b, &bom_1, "5");
    c.change(&first, |s| s.operation_yields = vec![dec("90")]);
    let bom_2 = c.bom(&b, &[(&a, "1"), (&p, "3")]);
    c.operation(&bom_2, "W", "1", "8");
    let second = c.make(&b, &bom_2, "5");
    c.change(&second, |s| {
        s.operation_yields = vec![dec("80")];
        s.priority = 2;
    });
    let (mut snapshot, input) = c.finish();
    snapshot.boms[0].components[0].component_yield_pct = dec("98.039216");
    let costs = standard_costs(&snapshot, &input)?;
    let total = |source| costs.by_source[source].cost.total().map(|n| n.round_dp(6));
    assert_eq!(total(&source_a), Some(dec("17.010526")));
    assert_eq!(total(&first), Some(dec("58.900585")));
    assert_eq!(total(&second), Some(dec("68.763158")));
    assert_eq!(costs.preferred[&node(&b)], first);

    let cost = &costs.by_source[&source_a];
    assert_eq!(cost.parts[0].quantity, dec("2") / dec("0.98039216"));
    assert_eq!(cost.parts[0].net_quantity, dec("2"));
    let operation = &cost.operations[0];
    assert_eq!(operation.setup_s, dec("1800"));
    assert_eq!(operation.standard_lot_qty, Some(dec("10")));
    assert_eq!(operation.labor_rate, dec("30"));
    Ok(())
}

#[test]
fn several_operations_and_a_zero_cost_add_up() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W1", "30", "50");
    c.rate("W2", "0", "8");
    let part = c.part("gift", "0");
    let item = c.plan.item("item");
    let bom = c.bom(&item, &[(&part, "7")]);
    c.operation(&bom, "W1", "1", "10");
    c.operation(&bom, "W2", "0.25", "4");
    c.make(&item, &bom, "10");
    // W1: 0.2 hours. W2: 0.025 + 0.25 hours.
    assert_cost(&c.costs()?, &item, ["0", "6", "12.2"]);
    Ok(())
}

#[test]
fn preference_follows_priority_and_then_the_key() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W", "60", "0");
    let item = c.part("item", "100");
    let mut sources = Vec::new();
    for rate in ["1", "2", "3"] {
        let bom = c.bom(&item, &[]);
        c.operation(&bom, "W", "0", rate);
        sources.push(c.make(&item, &bom, "1"));
    }
    // The purchase has the smallest key but a worse priority. A long lead
    // time does not matter, unlike in MRP.
    c.change(&key("source-1"), |s| s.priority = 5);
    c.change(&sources[1], |s| {
        s.id = key("source-98");
        s.lead_time_days = 90;
    });
    c.change(&sources[0], |s| s.priority = 2);
    // Equal priority, so the key decides.
    c.change(&sources[2], |s| s.id = key("source-99"));
    let costs = c.costs()?;
    assert_eq!(costs.preferred[&node(&item)], key("source-98"));
    assert_cost(&costs, &item, ["0", "30", "0"]);
    // The other sources keep their own cost.
    assert_eq!(costs.by_source[&key("source-1")].cost.material, dec("100"));
    assert_eq!(costs.by_source[&sources[0]].cost.labor, dec("60"));
    assert_eq!(costs.by_source.len(), 4);
    Ok(())
}

#[test]
fn a_phantom_adds_only_its_parts_from_its_make_source() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let bolt = c.part("bolt", "3");
    let plate = c.part("plate", "7");
    let kit = c.plan.item("kit");
    let item = c.plan.item("item");
    // The purchase of the kit has no unit cost. MRP never buys a phantom.
    c.plan.buy(&kit, 1);
    let inner = c.bom(&kit, &[(&bolt, "1")]);
    // No rate, no run rate and no lot: the operation of a phantom adds nothing.
    c.operation(&inner, "unknown", "1", "0");
    let kit_source = c.plan.make(&kit, &inner, 1);
    let outer = c.bom(&item, &[(&kit, "2"), (&plate, "1")]);
    c.operation(&outer, "W", "1", "10");
    let source = c.make(&item, &outer, "10");
    let (mut snapshot, input) = c.finish();
    for policy in &mut snapshot.policies {
        policy.phantom = policy.item_id == kit.item_id;
    }
    for (bom, line, pct) in [(0, "K-10", "80"), (1, "I-10", "80")] {
        let line_def = &mut snapshot.boms[bom].components[0];
        line_def.durable_key = line.into();
        line_def.component_yield_pct = dec(pct);
    }
    let costs = standard_costs(&snapshot, &input)?;
    let parts = &costs.by_source[&source].parts;
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].path, ["I-10", "K-10"]);
    assert_eq!(parts[0].component_item_id, bolt.item_id);
    assert_eq!(parts[0].quantity, dec("3.125"));
    assert_eq!(parts[0].net_quantity, dec("2"));
    assert_eq!(parts[1].component_item_id, plate.item_id);
    assert_cost(&costs, &item, ["16.375", "6", "10"]);
    assert_cost(&costs, &kit, ["3.75", "0", "0"]);
    assert_eq!(costs.preferred[&node(&kit)], kit_source);
    Ok(())
}

#[test]
fn only_sources_of_the_cost_interval_count() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    let calendar = c.plan.calendar(127);
    let second = c.plan.site(&calendar);
    let here = c.part("item", "9");
    let there = c.plan.item_at("item", &second);
    c.plan.transfer(&there, &here.site_location_id, 1);
    // This transfer ended yesterday. Together with the other one it would be a cycle.
    let old = c.plan.transfer(&here, &second, 1);
    c.change(&old, |s| s.expiration_date = Some(day(-1)));
    // An inactive source is no source at all.
    let off = c.plan.transfer(&here, &second, 1);
    c.change(&off, |s| s.active = false);
    let costs = c.costs()?;
    assert_cost(&costs, &there, ["9", "0", "0"]);
    assert_eq!(costs.by_source.len(), 2);
    Ok(())
}

#[test]
fn a_later_source_has_a_cost_in_a_longer_interval() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    c.rate("W", "60", "0");
    let item = c.part("item", "9");
    let bom = c.bom(&item, &[]);
    c.operation(&bom, "W", "0", "1");
    let later = c.make(&item, &bom, "1");
    c.change(&later, |s| s.effective_date = Some(day(60)));
    c.change(&key("source-1"), |s| s.priority = 2);
    let (mut snapshot, input) = c.finish();
    let one_day = standard_costs(&snapshot, &input)?;
    assert_eq!(one_day.by_source.len(), 1);
    snapshot.calc_horizon_date = day(90);
    let costs = standard_costs(&snapshot, &input)?;
    assert_eq!(costs.by_source[&later].cost.labor, dec("60"));
    // The preferred source must be valid on the first day.
    assert_cost(&costs, &item, ["9", "0", "0"]);
    Ok(())
}

#[test]
fn row_order_does_not_change_the_result() -> Result<(), CostErrors> {
    let build = || {
        let mut c = Catalog::default();
        c.rate("W", "30", "50");
        let parts = ["a", "b", "c"].map(|n| c.part(n, "1.7"));
        let low = c.plan.item("low");
        let top = c.plan.item("top");
        let bom = c.bom(&low, &[(&parts[0], "1.3"), (&parts[1], "0.7")]);
        c.operation(&bom, "W", "0.3", "7");
        c.make(&low, &bom, "3");
        let bom = c.bom(&top, &[(&low, "3"), (&parts[2], "1")]);
        c.operation(&bom, "W", "0.3", "7");
        c.make(&top, &bom, "3");
        c.finish()
    };
    let (snapshot, input) = build();
    let (mut shuffled, _) = build();
    shuffled.sources.reverse();
    shuffled.policies.reverse();
    shuffled.boms.reverse();
    assert_eq!(
        standard_costs(&snapshot, &input)?,
        standard_costs(&shuffled, &input)?
    );
    Ok(())
}

#[test]
fn the_price_of_a_source_wins_over_the_one_of_the_item() -> Result<(), CostErrors> {
    let mut c = Catalog::default();
    let item = c.part("part", "20");
    let second = c.plan.buy(&item, 1);
    // Nobody needs the price of an item if each of its purchase sources has one.
    let alone = c.plan.item("alone");
    let only = c.plan.buy(&alone, 1);
    c.input.source_costs = [(second.clone(), dec("18.4")), (only.clone(), dec("7"))].into();
    let costs = c.costs()?;
    let preferred = costs.preferred[&node(&item)].clone();
    let price = |id| costs.by_source[id].cost.material;
    assert_eq!(costs.by_source.len(), 3);
    assert_eq!(price(&second), dec("18.4"));
    assert_eq!(price(&only), dec("7"));
    let first = costs
        .by_source
        .keys()
        .find(|id| **id != second && **id != only);
    assert_eq!(first.map(price), Some(dec("20")));
    assert_cost(
        &costs,
        &item,
        [if preferred == second { "18.4" } else { "20" }, "0", "0"],
    );
    Ok(())
}

#[test]
fn two_steps_charge_only_units_that_reach_the_bench() -> Result<(), CostErrors> {
    let mut catalog = Catalog::default();
    catalog.rate("press", "10", "0");
    catalog.rate("bench", "10", "0");
    let plate = catalog.part("plate", "1");
    let cover = catalog.part("cover", "1");
    let gear = catalog.plan.item("gear");
    let revision = catalog.bom(&gear, &[(&plate, "1"), (&cover, "1")]);
    catalog.operation(&revision, "press", "0", "10");
    catalog.operation(&revision, "bench", "0", "10");
    let source = catalog.make(&gear, &revision, "200");
    catalog.change(&source, |s| s.operation_yields = vec![dec("95"), dec("90")]);
    let (mut snapshot, input) = catalog.finish();
    let line = &mut snapshot.boms[0].components[1];
    line.operation_index = 1;
    line.component_yield_pct = dec("95");
    let costs = standard_costs(&snapshot, &input)?;
    // Two hundred plates and covers each. Labor costs 390 for 171 good gears.
    let cost = &costs.by_source[&source].cost;
    assert_eq!(cost.material.round_dp(6), dec("2.339181"));
    assert_eq!(cost.labor.round_dp(6), dec("2.280702"));
    Ok(())
}
