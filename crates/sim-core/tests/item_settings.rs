//! Item settings of a policy: what each mode changes, and what stays.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::sync::Arc;

use common::random_plant::{DAYS, all_variants, plant as random_plant};
use common::{Plant, PlantBuilder, step, units};
use mrp_core::fixture::SnapshotBuilder;
use mrp_core::{
    ExtKey, ItemPlanningPolicy, LotSizingRule, NodeKey, PlanningMethod, PoolNodeKey, SourceType,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::SimError;
use sim_core::demand::AverageDemand;
use sim_core::fixture::{DAY_S, date, sale, settings};
use sim_core::input::{PlanningInputs, StartData};
use sim_core::item_settings::{ItemChange, apply};
use sim_core::matrix::matrix;
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{
    CombineDays, EventVariants, ItemGroup, ItemSettings, Policy, Range, RunSettings,
};
use sim_core::world::Opening;

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn read(value: Value) -> ItemSettings {
    serde_json::from_value(value).unwrap()
}

/// A pump of a frame, four bolts and some grease. The frame needs two pieces of steel, which
/// the other site buys and sends. The other items have no sale.
struct Shop {
    plant: Plant,
    pump: PoolNodeKey,
    frame: PoolNodeKey,
    steel: PoolNodeKey,
    far_steel: PoolNodeKey,
    bolt: PoolNodeKey,
    grease: PoolNodeKey,
}

const SIMULATED: u32 = 20;

fn shop(change: impl FnOnce(&mut Plant)) -> Shop {
    let mut b = PlantBuilder::new(200);
    let [pump, frame, steel, bolt, grease] =
        ["pump", "frame", "steel", "bolt", "grease"].map(|name| b.item(name));
    let site = pump.site_location_id.clone();
    b.station("M1", &site, &[(0, DAY_S)], &[]);
    let east = b.site(&[], 0);
    let far_steel = b.catalog.item_at("steel", &east);
    b.make(
        &pump,
        2,
        vec![step(10, "M1", 0, 600)],
        &[
            (&frame, units(1), 0),
            (&bolt, units(4), 0),
            (&grease, dec("0.25"), 0),
        ],
    );
    b.make(
        &frame,
        1,
        vec![step(10, "M1", 0, 600)],
        &[(&steel, units(2), 0)],
    );
    b.catalog.transfer(&steel, &east, 2);
    b.catalog.buy(&far_steel, 5);
    b.catalog.buy(&bolt, 3);
    b.catalog.buy(&grease, 4);
    for name in ["fixed", "point", "level", "none"] {
        let node = b.item(name);
        b.catalog.buy(&node, 1);
    }
    let sales = (0..SIMULATED).step_by(5);
    let mut plant = b.build(Opening {
        stock: vec![(bolt.clone(), units(100)), (steel.clone(), units(10))],
        sales: sales
            .map(|day| sale(&day.to_string(), &pump, 9, day))
            .collect(),
        ..Opening::default()
    });
    for row in &mut plant.catalog.policies {
        match row.item_id.0.as_str() {
            "pump" => row.safety_stock_qty = units(6),
            "bolt" => {
                row.safety_stock_qty = dec("2.5");
                row.lot_sizing_rule = LotSizingRule::Poq;
                row.period_order_days = Some(10);
            }
            "grease" => row.combine_days = 0,
            "fixed" => {
                row.lot_sizing_rule = LotSizingRule::Foq;
                row.fixed_order_qty = Some(units(20));
            }
            "point" => {
                row.planning_method = PlanningMethod::Rop;
                row.lot_sizing_rule = LotSizingRule::Foq;
                row.fixed_order_qty = Some(dec("12.5"));
                row.reorder_point_qty = Some(units(7));
            }
            "level" => {
                row.planning_method = PlanningMethod::Rop;
                row.lot_sizing_rule = LotSizingRule::MinMax;
                row.reorder_point_qty = Some(units(5));
                row.max_stock_qty = Some(units(30));
            }
            "none" => row.planning_method = PlanningMethod::None,
            _ => {}
        }
    }
    let boms = &mut plant.catalog.boms;
    boms[0].components[1].component_yield_pct = dec("97.087379");
    let sources = plant.catalog.sources.iter_mut();
    for source in sources.filter(|source| source.source_type == SourceType::Make) {
        source.operation_yields = vec![units(if source.item_id.0 == "pump" { 90 } else { 100 })];
    }
    change(&mut plant);
    Shop {
        plant,
        pump,
        frame,
        steel,
        far_steel,
        bolt,
        grease,
    }
}

fn key(node: &PoolNodeKey) -> NodeKey {
    NodeKey {
        item_id: node.item_id.clone(),
        site_location_id: node.site_location_id.clone(),
    }
}

/// What one policy changes in the shop.
struct Changed {
    inputs: PlanningInputs,
    rows: Vec<ItemChange>,
}

impl Changed {
    /// The planning policy of an item at the first site.
    fn item(&self, name: &str) -> &ItemPlanningPolicy {
        let mut rows = self.inputs.snapshot.policies.iter();
        let found = rows.find(|row| row.item_id.0 == name && row.site_location_id.0 == "site");
        found.unwrap()
    }

    fn row(&self, group: ItemGroup) -> &ItemChange {
        let mut rows = self.rows.iter();
        rows.find(|row| row.group == group).unwrap()
    }
}

fn policy(item_settings: Value) -> Policy {
    Policy {
        item_settings: read(item_settings),
        combine_days: Some(CombineDays::Item),
        ..Policy::new("changed")
    }
}

fn try_change(plant: &Plant, policy: &Policy) -> Result<Changed, SimError> {
    let mut inputs = plant.inputs();
    let demand = plant.demand(&settings(SIMULATED, &["base"]));
    let rows = apply(&mut inputs, policy, &plant.context(), &demand)?;
    Ok(Changed { inputs, rows })
}

fn change(plant: &Plant, item_settings: Value) -> Changed {
    try_change(plant, &policy(item_settings)).unwrap()
}

#[test]
fn an_entry_of_an_item_wins_over_its_group() {
    let shop = shop(|_| {});
    let entry = |item: &str, settings: Value| {
        let mut entry = json!({"item": item, "site": "site"});
        let fields = settings.as_object().unwrap().clone();
        entry.as_object_mut().unwrap().extend(fields);
        entry
    };
    let changed = change(
        &shop.plant,
        json!({
            "safety_stock_days": {"set": 2},
            "order_early_days": {"purchased": {"set": 1}},
            "items": [
                entry("bolt", json!({"safety_stock_qty": {"set": "11"}, "order_early_days": {"set": 4}})),
                entry("frame", json!({"order_period_days": {"set": 5}, "planned_yield_pct": {"set": "95"}})),
                entry("pump", json!({"scrap_allowance_pct": {"set": "7"}}))
            ]
        }),
    );
    // The own quantity replaces the days of the group. The other items keep the group.
    assert_eq!(changed.item("bolt").safety_stock_qty, units(11));
    assert_ne!(changed.item("pump").safety_stock_qty, units(6));
    let early = ["bolt", "grease"].map(|name| changed.item(name).order_early_days);
    assert_eq!(early, [4, 1]);
    assert_eq!(changed.item("frame").combine_days, 5);
    // The allowance belongs to the parent item, so the lines of the pump change.
    let lines = &changed.inputs.snapshot.boms[0].components;
    assert_eq!(lines[1].component_yield_pct, dec("93.457944"));
}

#[test]
fn an_entry_changes_only_its_item_and_also_a_combined_period() {
    let shop = shop(|_| {});
    let settings = |value| Policy {
        combine_days: Some(CombineDays::Days(20)),
        ..policy(value)
    };
    let entry =
        json!({"items": [{"item": "pump", "site": "site", "order_period_days": {"set": 9}}]});
    let changed = try_change(&shop.plant, &settings(entry)).unwrap();
    let stored = shop.plant.inputs();
    for (row, before) in changed
        .inputs
        .snapshot
        .policies
        .iter()
        .zip(&stored.snapshot.policies)
    {
        let mut expected = before.clone();
        if row.item_id.0 == "pump" {
            expected.combine_days = 9;
        }
        assert_eq!(*row, expected);
    }
    let rows = &changed.rows;
    assert_eq!((rows.len(), rows[0].items, rows[0].changed), (1, 1, 1));
    // A change of the group does not win over the combined days.
    let group = try_change(
        &shop.plant,
        &settings(json!({"order_period_days": {"set": 9}})),
    );
    let pump = group.unwrap().item("pump").combine_days;
    assert_eq!(pump, stored.snapshot.policies[0].combine_days);
}

#[test]
fn an_entry_without_an_item_or_an_effect_names_the_reason() {
    let shop = shop(|_| {});
    let error = |item: &str, change: &str, value: Value| {
        let entry = json!({"items": [{"item": item, "site": "site", change: value}]});
        let error = try_change(&shop.plant, &policy(entry))
            .map(|_| ())
            .unwrap_err();
        error.to_string().lines().next().unwrap().to_owned()
    };
    assert_eq!(
        error("nut", "order_early_days", json!({"set": 1})),
        "invalid data setup: item nut at site has no planning policy"
    );
    for (item, setting, value, label) in [
        ("pump", "order_early_days", json!({"set": 1}), "Order early"),
        (
            "fixed",
            "order_period_days",
            json!({"set": 1}),
            "Order period",
        ),
        (
            "bolt",
            "planned_yield_pct",
            json!({"set": "90"}),
            "Planned yield",
        ),
    ] {
        assert_eq!(
            error(item, setting, value),
            format!("invalid data setup: {label} has no effect on item {item} at site")
        );
    }
}

#[test]
fn the_entries_of_items_have_the_rules_of_a_group() {
    let entry = |item: &str| json!({"item": item, "site": "S", "order_period_days": {"set": 0}});
    let mut both = entry("B");
    both["order_period_days"] = json!({"set": 3});
    both["safety_stock_qty"] = json!({"set": "1"});
    both["safety_stock_days"] = json!({"set": 1});
    let empty = json!({"item": "C", "site": "S"});
    let settings = json!({"items": [entry("A"), both, empty, {"item": "B", "site": "S", "order_early_days": {"set": 1}}]});
    let run = RunSettings::new(date(0), vec![policy(settings)]);
    let error = run.validate(1).unwrap_err();
    let faults = error.setting_faults().iter().map(ToString::to_string);
    assert_eq!(
        faults.collect::<Vec<_>>(),
        [
            "policies[0].item_settings.items[0].order_period_days.set must be from 1 to 366",
            "policies[0].item_settings.items[1].safety_stock_days cannot be used together with Safety stock",
            "policies[0].item_settings.items[2] must have a change",
            "policies[0].item_settings.items[3] is equal to the item and the site of entry 2",
        ]
    );
    // An entry keeps its form in the stored settings.
    let settings = read(json!({"items": [both_form()]}));
    assert_eq!(
        serde_json::to_value(settings).unwrap(),
        json!({"items": [both_form()]})
    );
}

fn both_form() -> Value {
    json!({"item": "B", "site": "S", "safety_stock_qty": {"percent": "10"}, "order_early_days": {"set": 2}})
}

fn numbers(row: &ItemChange) -> (u32, u32, Option<Decimal>, Option<Decimal>) {
    (
        row.items,
        row.changed,
        row.average_before,
        row.average_after,
    )
}

// Test 1 of the order.
#[test]
fn each_mode_changes_the_safety_stock_of_its_items() {
    let shop = shop(|_| ());
    let stored = |value| {
        let changed = change(&shop.plant, value);
        ["pump", "frame", "bolt"].map(|name| changed.item(name).safety_stock_qty)
    };
    let (six, bolts) = (units(6), dec("2.5"));
    let zero = Decimal::ZERO;
    assert_eq!(stored(json!({})), [six, zero, bolts]);
    let set = json!({"safety_stock_qty": {"set": "4.5"}});
    assert_eq!(stored(set), [dec("4.5"); 3]);
    // Whole units stay whole and go up. Other quantities keep their decimal places.
    let up = json!({"safety_stock_qty": {"percent": "20"}});
    assert_eq!(stored(up), [units(8), zero, units(3)]);
    let down = json!({"safety_stock_qty": {"percent": "-20"}});
    assert_eq!(stored(down), [units(5), zero, units(2)]);
    let none = json!({"safety_stock_qty": {"percent": "-100"}});
    assert_eq!(stored(none), [zero; 3]);
    let groups = json!({"safety_stock_qty": {"purchased": {"percent": "50"},
                                              "finished": {"set": "10"}}});
    assert_eq!(stored(groups.clone()), [units(10), zero, dec("3.75")]);

    let rows = change(&shop.plant, groups).rows;
    let groups: Vec<_> = rows.iter().map(|row| (row.setting, row.group)).collect();
    let key = "safety_stock_qty";
    assert_eq!(
        groups,
        [(key, ItemGroup::Purchased), (key, ItemGroup::Finished)]
    );
    // Two places of the steel, bolts, grease and three others. MRP does not plan "none".
    let average = |sum: Decimal| Some((sum / units(7)).round_dp(6).normalize());
    let bolts = (7, 1, average(bolts), average(dec("3.75")));
    assert_eq!(numbers(&rows[0]), bolts);
    assert_eq!(numbers(&rows[1]), (1, 1, Some(six), Some(units(10))));
}

#[test]
fn days_of_safety_stock_use_the_average_demand() {
    let shop = shop(|_| ());
    let demand = shop.plant.demand(&settings(SIMULATED, &["base"]));
    let daily = |node| demand.daily(&key(node));
    // 36 pumps in 20 days. The yield of 90 percent needs 40 frames.
    assert_eq!(daily(&shop.pump), dec("1.8"));
    assert_eq!(daily(&shop.frame), units(2));
    // 3 percent more bolts.
    assert_eq!(daily(&shop.bolt), dec("8.24"));
    assert_eq!(daily(&shop.grease), dec("0.5"));
    assert_eq!(
        (daily(&shop.steel), daily(&shop.far_steel)),
        (units(4), units(4))
    );
    let whole = |node: &PoolNodeKey| demand.is_whole(&node.item_id);
    assert!(whole(&shop.pump) && whole(&shop.bolt) && !whole(&shop.grease));

    let changed = change(&shop.plant, json!({"safety_stock_days": {"set": 3}}));
    let stock = |name| changed.item(name).safety_stock_qty;
    assert_eq!(
        [stock("pump"), stock("frame"), stock("steel")],
        [6, 6, 12].map(units)
    );
    // The allowance gives 24.72 bolts, but nobody buys a part of a bolt.
    assert_eq!((stock("bolt"), stock("grease")), (units(25), dec("1.5")));
    assert_eq!(stock("fixed"), Decimal::ZERO);
}

// Test 24 of the whole units.
#[test]
fn a_whole_item_gets_whole_calculated_quantities() {
    let grease = |whole: bool, quantity: &str| {
        shop(|plant| {
            plant.catalog.boms[0].components[2].quantity_per_unit = dec(quantity);
            if whole {
                plant.make_whole(&ExtKey("grease".into()));
            }
        })
    };
    let stock = |shop: &Shop| {
        let days = json!({"safety_stock_days": {"set": 3}});
        change(&shop.plant, days).item("grease").safety_stock_qty
    };
    // Two pumps start on each day, so 4.3 units are the need of a day.
    assert_eq!(stock(&grease(false, "2.15")), dec("12.9"));
    let shop = grease(true, "2.15");
    let demand = shop.plant.demand(&settings(SIMULATED, &["base"]));
    assert_eq!(demand.daily(&key(&shop.grease)), dec("4.3"));
    assert!(demand.is_whole(&shop.grease.item_id));
    assert_eq!(stock(&shop), units(13));

    // The vendor needs 4 days and the next plan comes one day later. An order covers 7 days.
    let rop = json!({"planning_method": {"set": "rop"}});
    let values = |shop: &Shop| {
        let changed = change(&shop.plant, rop.clone());
        let row = changed.item("grease");
        (row.reorder_point_qty.unwrap(), row.fixed_order_qty.unwrap())
    };
    assert_eq!(values(&grease(false, "2.15")), (dec("21.5"), dec("30.1")));
    assert_eq!(values(&shop), (units(22), units(31)));
}

#[test]
fn the_smallest_calculated_order_of_a_whole_item_is_one_unit() {
    // The frame passes on so little demand that its steel rounds to zero.
    let order = |whole: bool| {
        let shop = shop(|plant| {
            for bom in &mut plant.catalog.boms {
                bom.components[0].quantity_per_unit = Decimal::new(1, 6);
            }
            // The first site buys the steel itself.
            let steel = plant.catalog.sources.iter_mut();
            for source in steel.filter(|source| source.item_id.0 == "steel") {
                source.active = source.source_type == SourceType::Buy;
                source.site_location_id.0 = "site".into();
            }
            if whole {
                plant.make_whole(&ExtKey("steel".into()));
            }
        });
        let changed = change(&shop.plant, json!({"planning_method": {"set": "rop"}}));
        changed.item("steel").fixed_order_qty
    };
    assert_eq!(order(false), Some(Decimal::new(1, 6)));
    assert_eq!(order(true), Some(units(1)));
}

#[test]
fn only_dated_sales_of_the_simulated_days_are_demand() {
    let shop = shop(|plant| {
        let pump = plant.opening.sales[0].node.clone();
        plant
            .opening
            .sales
            .push(sale("later", &pump, 500, SIMULATED));
        let bolt = sim_core::fixture::node("bolt", "site");
        let mut overdue = sale("overdue", &bolt, 1_000, 0);
        overdue.need_date = date(0).pred_opt().unwrap();
        plant.opening.sales.push(overdue);
        let mut project = bolt.clone();
        project.demand_pool_id.0 = "project".into();
        plant.opening.sales.push(sale("project", &project, 40, 3));
        plant.opening.sales.push(sale("bolts", &bolt, 20, 3));
        // The project pump needs common frames.
        let mut project = pump;
        project.demand_pool_id.0 = "project".into();
        plant.opening.sales.push(sale("special", &project, 9, 3));
    });
    let mut run = settings(SIMULATED - 5, &["base"]);
    run.warm_up_days = 5;
    let daily = |demand: &AverageDemand, node| demand.daily(&key(node));
    let demand = shop.plant.demand(&run);
    assert_eq!(daily(&demand, &shop.pump), dec("1.8"));
    assert_eq!(daily(&demand, &shop.frame), dec("2.5"));
    assert_eq!(
        daily(&demand, &shop.bolt),
        dec("8.24") * dec("1.25") + units(1)
    );

    // An isolated frame stays in the pool of its pump, but its steel is common.
    let mut plant = shop.plant.clone();
    plant.catalog.policies[1].pool_isolated = true;
    let demand = plant.demand(&run);
    assert_eq!(daily(&demand, &shop.frame), units(2));
    assert_eq!(daily(&demand, &shop.steel), units(5));
}

#[test]
fn a_period_changes_only_where_the_policy_does_not_replace_it() {
    let mut shop = shop(|plant| plant.catalog.policies[0].combine_days = 4);
    let days = |changed: &Changed| {
        let frame = changed.item("frame").combine_days;
        let pump = changed.item("pump").combine_days;
        let bolt = changed.item("bolt").period_order_days;
        (pump, frame, bolt, changed.item("grease").combine_days)
    };
    let up = json!({"order_period_days": {"percent": "25"}});
    let changed = change(&shop.plant, up.clone());
    assert_eq!(days(&changed), (5, 1, Some(13), 0));
    let set = json!({"order_period_days": {"set": 7}});
    assert_eq!(days(&change(&shop.plant, set.clone())), (7, 7, Some(7), 7));
    // A period is at least one day, but a stored zero stays zero.
    let none = json!({"order_period_days": {"percent": "-100"}});
    assert_eq!(days(&change(&shop.plant, none)), (1, 1, Some(1), 0));

    // With its own number, the policy replaces the periods of the items that are only made.
    for row in &mut shop.plant.catalog.policies[..2] {
        row.combine_days = 9;
    }
    let mut fixed = policy(set);
    fixed.combine_days = Some(CombineDays::Days(9));
    let changed = try_change(&shop.plant, &fixed).unwrap();
    assert_eq!(days(&changed), (9, 9, Some(7), 7));
    for group in [ItemGroup::Assembly, ItemGroup::Finished] {
        assert_eq!(numbers(changed.row(group)), (0, 0, None, None));
    }
    // Two places of the steel, the bolts and the grease.
    assert_eq!(changed.row(ItemGroup::Purchased).items, 4);
}

#[test]
fn quantities_change_only_the_items_that_use_them() {
    let shop = shop(|plant| {
        // Nobody uses this value, because MRP orders each need of the frame.
        plant.catalog.policies[1].fixed_order_qty = Some(units(8));
    });
    let all = json!({
        "fixed_order_qty": {"percent": "10"}, "reorder_point_qty": {"set": "9"},
        "max_stock_qty": {"percent": "-10"}, "order_early_days": {"set": 3}
    });
    let changed = change(&shop.plant, all);
    let fixed = |name| changed.item(name).fixed_order_qty;
    assert_eq!(fixed("fixed"), Some(units(22)));
    assert_eq!(fixed("point"), Some(dec("13.75")));
    assert_eq!(fixed("frame"), Some(units(8)));
    let point = |name| changed.item(name).reorder_point_qty;
    assert_eq!(
        (point("point"), point("level")),
        (Some(units(9)), Some(units(9)))
    );
    assert_eq!(point("fixed"), None);
    assert_eq!(changed.item("level").max_stock_qty, Some(units(27)));
    // The steel of the first site arrives by transfer, and MRP orders "point" by its stock.
    let early = [
        "bolt", "grease", "fixed", "steel", "point", "level", "none", "pump",
    ];
    let early = early.map(|name| changed.item(name).order_early_days);
    assert_eq!(early, [3, 3, 3, 0, 0, 0, 0, 0]);
    let rows: Vec<_> = changed.rows.iter().filter(|row| row.items > 0).collect();
    let rows: Vec<_> = rows.iter().map(|row| (row.setting, row.items)).collect();
    // The answer has the order of the settings list. The far steel counts too.
    let expected = [
        ("fixed_order_qty", 2),
        ("reorder_point_qty", 2),
        ("max_stock_qty", 1),
        ("order_early_days", 4),
    ];
    assert_eq!(rows, expected);
}

#[test]
fn the_planner_assumes_another_yield_allowance_and_forecast() {
    let shop = shop(|plant| {
        let mut forecast = SnapshotBuilder::default();
        let pump = forecast.item("pump");
        forecast.forecast(&pump, 10, 4);
        forecast.forecast(&pump, dec("0.5"), 8);
        plant.catalog.demands = forecast.build().demands;
    });
    let yields = |changed: &Changed| {
        let sources = changed.inputs.snapshot.sources.iter();
        let makes = sources.filter(|source| source.source_type == SourceType::Make);
        makes.map(|source| source.item_yield()).collect::<Vec<_>>()
    };
    let down = change(
        &shop.plant,
        json!({"planned_yield_pct": {"percent": "-10"}}),
    );
    assert_eq!(yields(&down), [units(81), units(90)]);
    // A percent ends at 100.
    let up = change(&shop.plant, json!({"planned_yield_pct": {"percent": "20"}}));
    assert_eq!(yields(&up), [units(100); 2]);
    let row = up.row(ItemGroup::Assembly);
    assert_eq!(numbers(row), (1, 0, Some(units(100)), Some(units(100))));
    let group = change(
        &shop.plant,
        json!({"planned_yield_pct": {"assembly": {"set": "75.5"}}}),
    );
    assert_eq!(yields(&group), [units(90), dec("75.5")]);
    // Every other source keeps its yield of 100.
    let mut others = down.inputs.snapshot.sources.iter();
    assert!(others.all(|s| s.source_type == SourceType::Make || s.item_yield() == units(100)));

    let rates = |changed: &Changed| {
        let lines = changed
            .inputs
            .snapshot
            .boms
            .iter()
            .flat_map(|bom| &bom.components);
        lines
            .map(|line| (units(100) / line.component_yield_pct - units(1)).round_dp(6))
            .collect::<Vec<_>>()
    };
    let zero = Decimal::ZERO;
    let more = change(
        &shop.plant,
        json!({"scrap_allowance_pct": {"percent": "50"}}),
    );
    assert_eq!(rates(&more), [zero, dec("0.045"), zero, zero]);
    // The group is the one of the parent. The averages are in percent.
    assert_eq!(
        numbers(more.row(ItemGroup::Finished)),
        (1, 1, Some(dec("1.5")), Some(dec("2.25")))
    );
    let set = change(
        &shop.plant,
        json!({"scrap_allowance_pct": {"assembly": {"set": "3"}}}),
    );
    assert_eq!(rates(&set), [zero, dec("0.03"), zero, dec("0.03")]);
    // The frame is made, so its loss is its own scrap. Its line keeps the stored allowance.
    let all = json!({"scrap_allowance_pct": {"set": "10"}});
    let set = change(&shop.plant, all.clone());
    let ten = dec("0.1");
    assert_eq!(rates(&set), [zero, ten, ten, ten]);
    // The two lines with a bought part count, with 3 and 0 percent.
    assert_eq!(
        numbers(set.row(ItemGroup::Finished)),
        (1, 1, Some(dec("1.5")), Some(units(10)))
    );
    let stored = shop_with_allowance_of_the_frame();
    let kept = change(&stored.plant, all);
    assert_eq!(rates(&kept), [dec("0.07"), ten, ten, ten]);

    let forecasts = |percent: &str| {
        let changed = change(&shop.plant, json!({"forecast_qty": {"percent": percent}}));
        let rows = changed.inputs.forecasts.iter();
        rows.map(|row| row.quantity).collect::<Vec<_>>()
    };
    assert_eq!(forecasts("15"), [units(12), dec("0.575")]);
    assert_eq!(forecasts("-100"), [zero, zero]);
}

fn shop_with_allowance_of_the_frame() -> Shop {
    shop(|plant| plant.catalog.boms[0].components[0].component_yield_pct = dec("93.457944"))
}

// Test 28 b of the scrap design.
#[test]
fn row_28_the_preferred_source_decides_what_is_made() {
    let mut b = PlantBuilder::new(60);
    let [both, made, steel] = ["both", "made", "steel"].map(|name| b.item(name));
    let site = both.site_location_id.clone();
    b.station("M1", &site, &[(0, DAY_S)], &[]);
    let east = b.site(&[], 0);
    let [far, far_steel] = ["made", "steel"].map(|name| b.catalog.item_at(name, &east));
    // The purchase is the first choice, and the site can also make the item.
    b.catalog.buy(&both, 3);
    b.make(
        &both,
        1,
        vec![step(10, "M1", 0, 600)],
        &[(&steel, units(1), 0)],
    );
    b.make(
        &made,
        1,
        vec![step(10, "M1", 0, 600)],
        &[(&steel, units(1), 0), (&both, units(1), 0)],
    );
    b.catalog.buy(&steel, 3);
    b.catalog.transfer(&far, &site, 1);
    b.catalog.transfer(&far_steel, &site, 1);
    let mut plant = b.build(Opening::default());
    for (priority, source) in (1..).zip(&mut plant.catalog.sources) {
        source.priority = priority;
    }
    let items: Vec<_> = plant.made_items().into_iter().collect();
    let expected = [&made, &far].map(key);
    assert_eq!(items, expected);
    for (node, group) in [
        (&both, ItemGroup::Purchased),
        (&steel, ItemGroup::Purchased),
        (&made, ItemGroup::Finished),
        (&far, ItemGroup::Finished),
    ] {
        assert_eq!(plant.context().group(&key(node)), Some(group));
    }
    // The allowance goes to all lines, because each part is bought.
    let changed = change(&plant, json!({"scrap_allowance_pct": {"set": "5"}}));
    let lines = changed
        .inputs
        .snapshot
        .boms
        .iter()
        .flat_map(|bom| &bom.components);
    assert!(
        lines
            .map(|line| (units(100) / line.component_yield_pct - units(1)).round_dp(6))
            .eq([dec("0.05"); 3])
    );
}

#[test]
fn a_shared_revision_cannot_have_two_allowances() {
    let shop = shop(|plant| {
        // Another item is made with the same parts as the frame, and nothing uses it.
        let row = plant.catalog.policies[1].clone();
        let mut twin = plant.catalog.sources[1].clone();
        twin.id.0 = "twin source".into();
        twin.item_id.0 = "twin".into();
        plant.catalog.policies.push(ItemPlanningPolicy {
            item_id: twin.item_id.clone(),
            ..row
        });
        plant.catalog.sources.push(twin);
    });
    let own = json!({"scrap_allowance_pct": {"finished": {"set": "3"}}});
    let error = try_change(&shop.plant, &policy(own)).err().unwrap();
    assert!(
        error.is_invalid_start() && error.to_string().contains("makes several items"),
        "{error}"
    );
    let same = json!({"scrap_allowance_pct": {"finished": {"set": "3"}, "assembly": {"set": "3"}}});
    let changed = change(&shop.plant, same);
    assert_eq!(changed.row(ItemGroup::Finished).items, 2);
}

#[test]
fn a_reorder_point_covers_the_lead_time_and_the_next_plan() {
    let rop = json!({"planning_method": {"set": "rop"}});
    let shop = shop(|plant| {
        plant.catalog.policies[0].safety_stock_qty = Decimal::ZERO;
        plant.catalog.policies[3].gr_processing_days = 1;
        // Bolts come in boxes of 25.
        plant.catalog.sources[4].order_multiple = Some(units(25));
        // The first site and its vendors are closed on day 2 and day 3.
        for day in [2, 3] {
            plant.catalog.calendars[0]
                .exceptions
                .insert(date(day), false);
        }
    });
    let changed = change(&shop.plant, rop.clone());
    let values = |changed: &Changed, name| {
        let row = changed.item(name);
        assert_eq!(row.planning_method, PlanningMethod::Rop, "{name}");
        assert_eq!(row.lot_sizing_rule, LotSizingRule::Foq, "{name}");
        (row.reorder_point_qty.unwrap(), row.fixed_order_qty.unwrap())
    };
    // An order of day 1 waits two closed days. So three working days and one day of
    // processing take 6 days, and one more day passes until the next plan. 7 * 8.24 bolts
    // are 57.68, and the safety stock of 2.5 follows. The period has 10 days.
    assert_eq!(values(&changed, "bolt"), (units(61), units(100)));
    // Without a period, an order covers 7 days.
    assert_eq!(values(&changed, "grease"), (dec("3.5"), dec("3.5")));
    let row = changed.row(ItemGroup::Purchased);
    assert_eq!((row.items, row.changed, row.not_possible), (6, 3, 1));
    assert_eq!((row.average_before, row.average_after), (None, None));
    // No demand, already a reorder point, a transfer, and no planning.
    let method = |name| changed.item(name).planning_method;
    assert_eq!(method("fixed"), PlanningMethod::Mrp);
    assert_eq!(
        changed.item("point"),
        change(&shop.plant, json!({})).item("point")
    );
    assert_eq!(method("steel"), PlanningMethod::Mrp);
    assert_eq!(
        (method("none"), method("pump")),
        (PlanningMethod::None, PlanningMethod::Mrp)
    );

    // The stock must last until the next plan in two weeks. An order covers two such
    // intervals, so the stock comes back to the reorder point.
    let mut slow = policy(rop.clone());
    slow.replan_days = 14;
    let changed = try_change(&shop.plant, &slow).unwrap();
    assert_eq!(values(&changed, "grease"), (units(10), units(14)));

    // The other settings of the policy act first or last.
    let more = json!({
        "planning_method": {"set": "rop"}, "safety_stock_days": {"set": 2},
        "order_period_days": {"set": 14}, "fixed_order_qty": {"percent": "100"},
        "reorder_point_qty": {"percent": "10"}, "order_early_days": {"set": 5}
    });
    let changed = change(&shop.plant, more);
    // 16.48 and 57.68 bolts round to 17 and 58. 75 bolts and 10 percent are 82.5.
    assert_eq!(values(&changed, "bolt"), (units(83), units(250)));
    assert_eq!(changed.item("bolt").order_early_days, 0);
}

/// Ten bolts are due on each day, and an order needs ten days. No bolt is in stock at the start.
#[test]
fn a_reorder_point_fills_an_empty_stock_and_keeps_every_date() {
    // One day only joins the needs of a day, so it is no period.
    for (combine_days, replan_days) in [(0, 1), (1, 1), (7, 7), (1, 7), (3, 4)] {
        let mut b = PlantBuilder::new(300);
        let bolt = b.item("bolt");
        b.station("M1", &bolt.site_location_id, &[(0, DAY_S)], &[]);
        b.catalog.buy(&bolt, 10);
        let sales = (0..120).map(|day| sale(&format!("{day:03}"), &bolt, 10, day));
        let mut plant = b.build(Opening {
            sales: sales.collect(),
            ..Opening::default()
        });
        plant.catalog.policies[0].combine_days = combine_days;
        // Nobody uses this value, and it is below the reorder point.
        plant.catalog.policies[0].max_stock_qty = Some(units(1));
        let rop = json!({"planning_method": {"set": "rop"}});
        let mut run = run_settings(&[("by need", json!({})), ("reorder point", rop)]);
        (run.warm_up_days, run.days) = (60, 60);
        for policy in &mut run.policies {
            policy.replan_days = replan_days;
        }
        let data = plant.changed(run);
        let row = data.inputs(&data.cases[1]).unwrap().snapshot.policies[0].clone();
        assert_eq!(row.max_stock_qty, None);
        let result = simulate(&data);
        for case in &result.cases {
            let trial = &case.trials()[0];
            let lines = (trial.lines_due, trial.lines_on_time);
            assert_eq!(
                lines,
                (60, 60),
                "{} {combine_days} {replan_days}",
                case.policy
            );
        }
    }
}

#[test]
fn an_error_of_a_change_names_the_setting_and_the_item() {
    let shop = shop(|plant| {
        for row in &mut plant.catalog.policies {
            row.durable_key = format!("{}\0{}", row.item_id.0, row.site_location_id.0);
        }
        plant.catalog.sources[4].max_order_qty = Some(dec("0.0005"));
    });
    let text = |items: Value| {
        let error = try_change(&shop.plant, &policy(items)).err().unwrap();
        error.to_string()
    };
    let rop = text(json!({"planning_method": {"set": "rop"}}));
    let start = "invalid data setup: Planning method cannot change item bolt at site: ";
    assert!(rop.starts_with(start), "{rop}");
    assert!(rop.contains("limit of 100000 lots"), "{rop}");
    let huge = "50000000000000000000000000000";
    let stock = text(json!({"safety_stock_qty": {"purchased": {"set": huge}}}));
    let start = "invalid data setup: Safety stock cannot change item ";
    assert!(stock.starts_with(start), "{stock}");
    assert!(stock.contains("overflow"), "{stock}");
}

#[test]
fn stored_values_win_against_calculated_ones() {
    let shop = shop(|plant| {
        plant.catalog.policies[3].reorder_point_qty = Some(units(11));
        plant.catalog.policies[4].fixed_order_qty = Some(units(8));
    });
    let changed = change(
        &shop.plant,
        json!({"planning_method": {"purchased": {"set": "rop"}}}),
    );
    let bolt = changed.item("bolt");
    assert_eq!(bolt.reorder_point_qty, Some(units(11)));
    assert_eq!(bolt.fixed_order_qty, Some(units(83)));
    let grease = changed.item("grease");
    assert_eq!(grease.fixed_order_qty, Some(units(8)));
    assert_eq!(grease.reorder_point_qty, Some(dec("2.5")));
}

#[test]
fn an_item_with_another_pool_stays_with_planning_by_need() {
    let rop = || json!({"planning_method": {"set": "rop"}});
    let isolated = shop(|plant| plant.catalog.policies[3].pool_isolated = true);
    // A project sale after the simulated days counts too, because no plan would order for it.
    let project = shop(|plant| {
        let mut bolt = sim_core::fixture::node("bolt", "site");
        bolt.demand_pool_id.0 = "project".into();
        plant.opening.sales.push(sale("project", &bolt, 4, 60));
    });
    for shop in [isolated, project] {
        let changed = change(&shop.plant, rop());
        assert_eq!(changed.item("bolt").planning_method, PlanningMethod::Mrp);
        assert_eq!(changed.item("grease").planning_method, PlanningMethod::Rop);
        // "fixed" has no demand.
        assert_eq!(changed.row(ItemGroup::Purchased).not_possible, 2);
    }
}

fn run_settings(policies: &[(&str, Value)]) -> RunSettings {
    let names: Vec<_> = policies.iter().map(|(name, _)| *name).collect();
    let mut settings = settings(SIMULATED, &names);
    for (policy, (_, items)) in settings.policies.iter_mut().zip(policies) {
        policy.item_settings = read(items.clone());
        policy.combine_days = Some(CombineDays::Item);
    }
    settings
}

// Test 2 of the order.
#[test]
fn a_change_without_an_effect_gives_a_warning() {
    let shop = shop(|plant| {
        for row in &mut plant.catalog.policies {
            row.safety_stock_qty = Decimal::ZERO;
            row.durable_key = format!("{}\0{}", row.item_id.0, row.site_location_id.0);
        }
    });
    let warnings = |policies: &[(&str, Value)]| shop.plant.changed(run_settings(policies)).warnings;
    let percent = json!({"safety_stock_qty": {"percent": "20"}});
    let expected = "Safety stock changes no item, because all values are 0.";
    let base = ("base", json!({}));
    assert_eq!(
        warnings(&[base.clone(), ("more", percent.clone())]),
        [expected]
    );
    let data = shop
        .plant
        .changed(run_settings(&[("more", percent.clone())]));
    assert!(
        data.cases[0]
            .item_changes
            .iter()
            .all(|row| row.changed == 0 && row.items > 0)
    );

    // Only one of two policies has no effect.
    let set = json!({"safety_stock_qty": {"set": "5"}});
    assert_eq!(
        warnings(&[base.clone(), ("more", percent), ("five", set)]),
        [
            "Policy more: Safety stock changes no item, because all values are 0.",
            "2 items keep their stored reorder points, which do not follow the changed safety \
             stock: level at site, point at site.",
        ]
    );
    let none = json!({
        "fixed_order_qty": {"assembly": {"set": "5"}},
        "order_period_days": {"finished": {"set": 1}}
    });
    assert_eq!(
        warnings(&[base, ("none", none)]),
        [
            "Fixed order quantity for assemblies changes no item, because no item has one.",
            "Order period for finished items changes no item, because the new values are equal to \
             the stored ones.",
        ]
    );
}

#[test]
fn settings_that_act_less_than_expected_give_a_warning() {
    let mut shop = shop(|plant| {
        for row in &mut plant.catalog.policies {
            row.durable_key = format!("{}\0{}", row.item_id.0, row.site_location_id.0);
        }
        plant.catalog.policies[3].planning_time_fence_days = 5;
    });
    let warnings = |shop: &Shop, items: Value| {
        let base = ("base", json!({}));
        let mut run = run_settings(&[base, ("changed", items)]);
        let range = || vec![Range::normal(units(0), units(5))];
        run.event_variants = EventVariants {
            assembly_scrap_pct: range(),
            ..EventVariants::default()
        };
        shop.plant.changed(run).warnings
    };
    let fence = "1 item has a planning time fence, so MRP orders nothing new before its end: \
                 bolt at site.";
    let early = json!({"order_early_days": {"set": 2}, "safety_stock_qty": {"percent": "10"}});
    assert_eq!(
        warnings(&shop, early),
        [
            fence,
            "2 items have a reorder point, so Order early has no effect on them. Use a safety \
             stock: level at site, point at site.",
            "2 items keep their stored reorder points, which do not follow the changed safety \
             stock: level at site, point at site.",
        ]
    );
    // The policy changes the reorder points itself.
    let points = json!({
        "safety_stock_qty": {"set": "5"}, "reorder_point_qty": {"set": "20"}
    });
    assert_eq!(warnings(&shop, points), [fence]);
    assert_eq!(
        warnings(&shop, json!({"planned_yield_pct": {"set": "85"}})),
        [
            fence,
            "2 items are used in whole units but have no order multiple, so a changed yield can \
             start a part of a unit: frame at site, pump at site.",
        ]
    );
    // MRP plans only whole pumps, so nobody can start a part of one.
    shop.plant.make_whole(&ExtKey("pump".into()));
    assert_eq!(
        warnings(&shop, json!({"planned_yield_pct": {"set": "85"}})),
        [
            fence,
            "1 item is used in whole units but has no order multiple, so a changed yield can \
             start a part of a unit: frame at site.",
        ]
    );
    assert_eq!(
        warnings(&shop, json!({"planning_method": {"set": "rop"}})),
        [
            fence,
            "A plan knows all sales from the start. This helps the policies that plan by need, so \
             do not compare them with a reorder point. Set Notice of sales in every condition.",
        ]
    );
    // Without item settings there is nothing to say.
    assert_eq!(warnings(&shop, json!({})), Vec::<String>::new());
}

#[test]
fn calculated_quantities_warn_about_small_part_needs_of_whole_items() {
    /// A shop with whole items, this yield of the pump and this allowance of its bolts.
    fn whole_shop(items: &[&str], yield_pct: i32, allowance: &str) -> Shop {
        shop(|plant| {
            for row in &mut plant.catalog.policies {
                row.durable_key = format!("{}\0{}", row.item_id.0, row.site_location_id.0);
            }
            for item in items {
                plant.make_whole(&ExtKey((*item).into()));
            }
            plant.catalog.boms[0].components[1].component_yield_pct =
                (units(100) / (units(1) + dec(allowance))).round_dp(6);
            for source in &mut plant.catalog.sources {
                if source.item_id.0 == "pump" {
                    source.operation_yields = vec![yield_pct.into()];
                }
            }
        })
    }
    let warning = |shop: &Shop, items: Value| {
        let warnings = shop
            .plant
            .changed(run_settings(&[("changed", items)]))
            .warnings;
        let mut found = warnings
            .into_iter()
            .filter(|text| text.contains("average demand"));
        let text = found.next();
        assert_eq!(found.next(), None);
        text
    };
    let text = |items: &str| {
        Some(format!(
            "{items} can get a calculated safety stock, reorder point or order quantity that is \
             too low, because each small order rounds its part need up to whole units and the \
             average demand does not count this: "
        ))
    };
    let with = |items: &str, names: &str| text(items).map(|text| format!("{text}{names}."));
    let days = json!({"safety_stock_days": {"set": 3}});
    let bolt = with("1 item", "bolt at site");

    let exact = whole_shop(&["bolt"], 100, "0");
    assert_eq!(warning(&exact, days.clone()), None);
    let stored = whole_shop(&["bolt"], 100, "0.02");
    assert_eq!(warning(&stored, days.clone()), bolt);
    assert_eq!(
        warning(&stored, json!({"planning_method": {"set": "rop"}})),
        bolt
    );
    assert_eq!(warning(&whole_shop(&["bolt"], 99, "0"), days.clone()), bolt);
    // Without whole units, no need rounds up.
    assert_eq!(warning(&whole_shop(&[], 99, "0.02"), days.clone()), None);
    // A stored quantity does not use the average demand.
    assert_eq!(
        warning(&stored, json!({"safety_stock_qty": {"set": "3"}})),
        None
    );

    // The values of the policy count, and they can also remove a loss.
    let more = json!({"safety_stock_days": {"set": 3}, "scrap_allowance_pct": {"set": "2"}});
    assert_eq!(warning(&exact, more), bolt);
    let lower = json!({"safety_stock_days": {"set": 3}, "planned_yield_pct": {"set": "99"}});
    assert_eq!(warning(&exact, lower), bolt);
    let none = json!({"safety_stock_days": {"set": 3}, "scrap_allowance_pct": {"set": "0"}});
    assert_eq!(warning(&stored, none), None);

    // The allowance of a policy leaves out the frame, because the site makes it.
    let mut frames = whole_shop(&["frame"], 100, "0");
    let more = json!({"safety_stock_days": {"set": 3}, "scrap_allowance_pct": {"set": "2"}});
    assert_eq!(warning(&frames, more), None);
    // So the policy cannot remove its stored allowance.
    frames.plant.catalog.boms[0].components[0].component_yield_pct = dec("93.457944");
    let none = json!({"safety_stock_days": {"set": 3}, "scrap_allowance_pct": {"set": "0"}});
    assert_eq!(warning(&frames, none), with("1 item", "frame at site"));

    // Each order for frames rounds up, so the frame needs more steel than the average.
    let chain = whole_shop(&["pump", "frame", "steel"], 90, "0");
    assert_eq!(
        warning(&chain, days),
        with("3 items", "frame at site, steel at site, steel at site-2")
    );
}

fn simulate(data: &StartData) -> sim_core::result::SimulationResult {
    let result = run(data, &NoRunWatch).unwrap();
    sim_core::result::validate(&result).unwrap();
    result
}

// Tests 3 and 9 of the order.
#[test]
fn a_setting_without_an_effect_gives_the_same_trials_on_random_plants() {
    let none = json!({
        "safety_stock_qty": {"percent": "0"}, "order_period_days": {"percent": "0"},
        "fixed_order_qty": {"percent": "0"}, "reorder_point_qty": {"percent": "0"},
        "max_stock_qty": {"percent": "0"}, "order_early_days": {"set": 0},
        "planned_yield_pct": {"percent": "0"}, "scrap_allowance_pct": {"percent": "0"},
        "forecast_qty": {"percent": "0"}
    });
    let more = json!({
        "safety_stock_days": {"set": 4}, "order_early_days": {"set": 2},
        "planned_yield_pct": {"set": "80"}, "scrap_allowance_pct": {"set": "25"}
    });
    let mut other = 0;
    for seed in 0..12 {
        let (plant, _) = random_plant(seed);
        let names = ["base", "empty", "nothing", "more"];
        let mut run = settings(DAYS, &names);
        run.seed = seed;
        run.trials = 2;
        run.event_variants = all_variants();
        run.conditions = matrix(&run.conditions, &run.event_variants);
        run.policies[1].item_settings = read(json!({}));
        run.policies[2].item_settings = read(none.clone());
        run.policies[3].item_settings = read(more.clone());
        run.validate(8).unwrap();
        // The run without any item setting, as it was before.
        let plain = {
            let mut run = run.clone();
            run.policies.truncate(1);
            let basis = plant.costs(&run);
            simulate(&plant.start(run, basis))
        };
        let data = plant.changed(run);
        let stored = data.bases[0].snapshot.clone();
        // Nothing set means the same inputs and not only equal ones.
        let shared = data.inputs(&data.cases[1]).unwrap();
        assert!(Arc::ptr_eq(&shared, &data.bases[0]));
        let result = simulate(&data);
        assert_eq!(data.bases[0].snapshot, stored);
        let [base, empty, nothing, more] = &result.cases[..] else {
            unreachable!("four cases")
        };
        assert_eq!(base.trials(), plain.cases[0].trials(), "plant {seed}");
        assert_eq!(empty.trials(), base.trials(), "plant {seed}");
        assert_eq!(nothing.trials(), base.trials(), "plant {seed}");
        other += usize::from(more.trials() != base.trials());

        // The costs and the first stock value of the changed policy are the stored ones.
        let costs = |policy: u32| {
            let rows = result
                .item_costs
                .iter()
                .filter(move |row| row.policy_number == policy);
            let rows = rows.map(|row| ((&row.item_id, &row.site_location_id), row.standard_cost));
            rows.collect::<std::collections::BTreeMap<_, _>>()
        };
        let known = costs(1);
        for (place, cost) in costs(4) {
            assert!(
                known.get(&place).is_none_or(|stored| *stored == cost),
                "{place:?}"
            );
        }
        let first = |start: usize| {
            let inputs = data.inputs(&data.cases[start]).unwrap();
            inputs.opening.stock.clone()
        };
        assert_eq!(first(3), first(0));
    }
    assert!(other > 8, "{other} plants with an effect");
}

#[test]
fn an_early_purchase_lies_in_stock_before_its_need() {
    // One screw for a sale on day 15. The vendor needs 4 days.
    let mut b = PlantBuilder::new(60);
    let screw = b.item("screw");
    b.catalog.buy(&screw, 4);
    b.first_site(&[5, 6, 12, 13], 0);
    let plant = b.build(Opening {
        sales: vec![sale("screw", &screw, 1, 15), sale("soon", &screw, 1, 5)],
        ..Opening::default()
    });
    let options = common::Options {
        days: 20,
        ..common::Options::default()
    };
    let arrivals = |days: u32| {
        let mut prepared = plant.prepare(&options);
        for row in &mut prepared.inputs.snapshot.policies {
            row.order_early_days = days;
        }
        let run = plant.run_prepared(&prepared, &options);
        assert!((0..2).all(|sale| run.shipped(sale).unwrap().0 / DAY_S <= [15, 5][sale]));
        let rows = run.log.arrived.iter().map(|row| row.0.0 / DAY_S);
        rows.collect::<Vec<_>>()
    };
    // Day 5 is closed, so the first screw comes on day 4 without any time for early days.
    assert_eq!(arrivals(0), [4, 15]);
    assert_eq!(arrivals(5), [4, 8]);
}
