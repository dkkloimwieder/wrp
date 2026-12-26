//! The choices of the start in a request: preset, orders and stock.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::collections::BTreeSet;

use serde_json::{Value, json};
use sim_core::settings::{GeneratedOrders, GeneratedStock, OrdersFrom, RunSettings, StartPreset};
use wamn_sim::{SimulationSettings, parse_settings};

fn with(fields: Value) -> Value {
    let mut document = json!({"start_date": "2026-01-05", "policies": [{"name": "base"}]});
    for (name, value) in fields.as_object().unwrap() {
        document[name] = value.clone();
    }
    document
}

fn read(fields: Value) -> SimulationSettings {
    parse_settings(&with(fields)).unwrap()
}

fn faults(fields: Value) -> Vec<String> {
    let Err(error) = parse_settings(&with(fields)) else {
        return Vec::new();
    };
    error
        .setting_faults()
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn orders(fields: Value) -> GeneratedOrders {
    let fields = json!({"orders_from": "generated", "generated_orders": fields});
    read(fields).run.generated_orders.unwrap()
}

#[test]
fn a_request_without_the_new_fields_is_live() {
    let read = read(json!({}));
    let run = &read.run;
    assert_eq!(run.orders_from, OrdersFrom::Live);
    let stored = serde_json::to_value(run).unwrap();
    assert_eq!(stored["stock_from"], "live");
    for name in ["start_preset", "generated_orders", "generated_stock"] {
        assert!(stored[name].is_null(), "{name}");
    }
    assert_eq!(read.start_from_default, ["stock_from"]);
    assert!(read.warm_up_omitted);
    // A stored run from before the choice has none of the fields.
    let mut old = stored;
    for name in [
        "start_preset",
        "orders_from",
        "stock_from",
        "generated_orders",
        "generated_stock",
    ] {
        old.as_object_mut().unwrap().remove(name);
    }
    let old: RunSettings = serde_json::from_value(old).unwrap();
    assert_eq!(old.effective_stock_from(), run.effective_stock_from());
}

#[test]
fn a_preset_fills_every_value_that_the_request_leaves_out() {
    for preset in StartPreset::ALL {
        let fields = json!({"start_preset": preset, "orders_from": "generated", "days": 100});
        let read = read(fields);
        let orders = GeneratedOrders::new(preset, 100);
        assert_eq!(read.run.generated_orders, Some(orders), "{preset:?}");
        assert_eq!(read.run.generated_stock, Some(GeneratedStock::default()));
        assert_eq!(read.run.start_preset, Some(preset));
        assert!(read.warm_up_omitted, "{preset:?}");
        let mut expected = vec![
            "stock_from",
            "generated_orders.min_days",
            "generated_orders.sales_days",
        ];
        if preset == StartPreset::Seasonal {
            expected.push("generated_orders.peak_day");
        }
        assert_eq!(read.start_from_default, expected);
    }
    let steady = read(json!({"orders_from": "generated"}));
    assert_eq!(steady.run.start_preset, Some(StartPreset::Steady));
}

#[test]
fn the_presets_have_the_values_of_the_contract() {
    let row = |preset| {
        let row = GeneratedOrders::new(preset, 90);
        let stock = GeneratedStock::default();
        json!([
            row.orders,
            row.items,
            row.load_percent,
            row.peak_percent,
            row.peak_day,
            row.peak_length_days,
            row.quantity_variation_percent,
            row.top_items_percent,
            row.min_qty,
            row.max_qty,
            stock.min_cover_days,
            stock.max_cover_days,
            stock.min_stock_percent,
            stock.max_stock_percent,
            stock.empty_items_percent
        ])
    };
    assert_eq!(
        row(StartPreset::Steady),
        json!([
            500, 500, 80, 100, null, null, 20, 60, null, null, 2, 10, 100, 100, 0
        ])
    );
    assert_eq!(
        row(StartPreset::Seasonal),
        json!([
            250, 250, 70, 160, 45, 42, 20, 60, null, null, 2, 10, 100, 100, 0
        ])
    );
    assert_eq!(
        row(StartPreset::Demo),
        json!([
            50, 5, null, null, null, null, null, null, 1, 10, 2, 10, 100, 100, 0
        ])
    );
}

#[test]
fn a_written_value_wins_over_the_preset() {
    let read = read(json!({
        "start_preset": "seasonal", "orders_from": "generated", "stock_from": "none",
        "generated_orders": {"orders": 300, "sales_days": 60}
    }));
    // The peak follows the written days.
    let orders = read.run.generated_orders.unwrap();
    assert_eq!(
        (orders.orders, orders.items, orders.peak_day),
        (300, 250, Some(30))
    );
    assert!(read.warm_up_omitted && read.run.generated_stock.is_none());
    let written = self::read(json!({
        "start_preset": "seasonal", "orders_from": "generated", "warm_up_days": 30,
        "generated_stock": {"seed": 9}
    }));
    assert_eq!(written.run.warm_up_days, 30);
    let stock = written.run.generated_stock.unwrap();
    assert_eq!((stock.seed, stock.max_stock_percent), (9, 100));
    // Live orders have no preset, and their generated stock has the same values.
    let live = self::read(json!({"stock_from": "generated"}));
    let expected = GeneratedStock::default();
    assert_eq!(live.run.generated_stock, Some(expected));
    assert_eq!(live.run.start_preset, None);
}

#[test]
fn one_form_of_the_quantities_replaces_the_other_one() {
    let range = orders(json!({"min_qty": 5}));
    assert_eq!((range.min_qty, range.max_qty), (Some(5), Some(10)));
    let shape = [
        range.load_percent,
        range.peak_percent,
        range.top_items_percent,
    ];
    assert_eq!(shape, [None; 3]);
    let load = read(json!({
        "start_preset": "demo", "orders_from": "generated",
        "generated_orders": {"load_percent": 60}
    }));
    let load = load.run.generated_orders.unwrap();
    assert_eq!(
        (load.load_percent, load.min_qty, load.max_qty),
        (Some(60), None, None)
    );
    let shape = [
        load.peak_percent,
        load.quantity_variation_percent,
        load.top_items_percent,
    ];
    assert_eq!(shape, [100, 20, 60].map(Some));
    // A peak brings its two other values, and a level demand has none.
    let peak = orders(json!({"peak_percent": 130}));
    assert_eq!((peak.peak_day, peak.peak_length_days), (Some(45), Some(42)));
    let level = read(json!({
        "start_preset": "seasonal", "orders_from": "generated",
        "generated_orders": {"peak_percent": 100}
    }));
    let level = level.run.generated_orders.unwrap();
    assert_eq!((level.peak_day, level.peak_length_days), (None, None));
}

#[test]
fn a_copy_of_the_settings_is_the_same_start() {
    for fields in [
        json!({"start_preset": "steady", "orders_from": "generated"}),
        json!({"start_preset": "seasonal", "orders_from": "generated", "stock_from": "live"}),
        json!({"start_preset": "demo", "orders_from": "generated"}),
        json!({"orders_from": "generated", "generated_orders": {"max_qty": 3}, "stock_from": "none"}),
        json!({"start_preset": "demo", "orders_from": "generated", "generated_orders": {"load_percent": 9}}),
        json!({"stock_from": "generated"}),
    ] {
        let first = read(fields).run;
        let copy = parse_settings(&serde_json::to_value(&first).unwrap()).unwrap();
        assert_eq!(copy.run, first);
        // Every value is there, so nothing follows another value except the first sale.
        let open: &[&str] = if first.generated_orders.is_some() {
            &["generated_orders.min_days"]
        } else {
            &[]
        };
        assert_eq!(copy.start_from_default, open);
    }
}

#[test]
fn values_that_do_not_belong_to_the_choice_are_faults() {
    assert_eq!(
        faults(json!({
            "start_preset": "demo", "generated_orders": {}, "stock_from": "none",
            "generated_stock": {}
        })),
        [
            "start_preset is possible only with orders_from generated",
            "generated_orders is possible only with orders_from generated",
            "generated_stock is possible only with stock_from generated",
        ]
    );
    assert_eq!(
        faults(json!({
            "orders_from": "data_set", "stock_from": "live", "stock_data_set": {"id": "x"}
        })),
        [
            "orders_data_set is required with orders_from data_set",
            "stock_data_set is possible only with stock_from data_set",
        ]
    );
    assert_eq!(
        faults(json!({"start_preset": "best", "orders_from": "erp", "stock_from": 5})),
        [
            "start_preset must be one of: steady, seasonal, demo",
            "orders_from must be one of: live, generated, data_set",
            "stock_from must be one of: live, generated, data_set, none",
        ]
    );
}

#[test]
fn the_rules_of_the_generated_orders_name_their_field() {
    let found =
        |fields: Value| faults(json!({"orders_from": "generated", "generated_orders": fields}));
    let one = |fields: Value, text: &str| assert_eq!(found(fields), [text]);
    one(
        json!({"load_percent": 50, "min_qty": 1}),
        "generated_orders.load_percent is not possible together with min_qty or max_qty",
    );
    one(
        json!({"max_qty": 5, "peak_percent": 150}),
        "generated_orders.peak_percent is possible only with load_percent",
    );
    one(
        json!({"peak_day": 5}),
        "generated_orders.peak_day is possible only with peak_percent above 100",
    );
    one(
        json!({"peak_percent": 120, "peak_day": 90}),
        "generated_orders.peak_day must be at most 89, because the top must be within sales_days (90)",
    );
    one(
        json!({"min_qty": 11, "max_qty": 10}),
        "generated_orders.min_qty must be at most max_qty (10)",
    );
    one(
        json!({"items": 5, "lines_per_order": 6}),
        "generated_orders.lines_per_order must be at most items (5)",
    );
    one(
        json!({"orders": 0}),
        "generated_orders.orders must be at least 1",
    );
    one(
        json!({"orders": 100_001}),
        "generated_orders.orders must be at most 100000",
    );
    one(
        json!({"items": "all"}),
        "generated_orders.items must be a whole number",
    );
    one(
        json!({"preset": "steady"}),
        "generated_orders.preset is not a known setting",
    );
    one(
        json!({"forecast_weeks": 5}),
        "generated_orders.forecast_weeks is not a known setting",
    );
    // Each wrong value has its own fault, and no rule judges a placeholder.
    assert_eq!(
        found(json!({"items": 0, "load_percent": 201, "site": 5})),
        [
            "generated_orders.site must be text",
            "generated_orders.items must be at least 1",
            "generated_orders.load_percent must be at most 200",
        ]
    );
    assert_eq!(
        faults(json!({"stock_from": "generated", "generated_stock": {
            "min_cover_days": 11, "max_cover_days": 10,
            "min_stock_percent": 101, "max_stock_percent": 100
        }})),
        [
            "generated_stock.min_cover_days must be at most max_cover_days (10)",
            "generated_stock.min_stock_percent must be at most max_stock_percent (100)",
        ]
    );
}

#[test]
fn one_written_number_never_gives_a_fault_about_a_number_of_the_preset() {
    // The items stay in the settings, so a copy with more orders sells more of them again.
    let few = orders(json!({"orders": 20}));
    assert_eq!((few.orders, few.items), (20, 500));
    for (fields, low, high) in [
        (json!({"min_qty": 20}), 20, 20),
        (json!({"max_qty": 5}), 1, 5),
        (json!({"min_qty": 5}), 5, 10),
    ] {
        let orders = orders(fields);
        assert_eq!((orders.min_qty, orders.max_qty), (Some(low), Some(high)));
    }
    let long = json!({"start_preset": "demo", "orders_from": "generated",
        "generated_orders": {"lines_per_order": 10}});
    let long = read(long).run.generated_orders.unwrap();
    assert_eq!((long.lines_per_order, long.items), (10, 10));
    for (fields, cover, percent) in [
        (json!({"max_cover_days": 1}), (1, 1), (100, 100)),
        (json!({"min_cover_days": 20}), (20, 20), (100, 100)),
        (json!({"max_stock_percent": 50}), (2, 10), (50, 50)),
        (json!({"min_stock_percent": 150}), (2, 10), (150, 150)),
    ] {
        let fields = json!({"stock_from": "generated", "generated_stock": fields});
        let stock = read(fields).run.generated_stock.unwrap();
        assert_eq!((stock.min_cover_days, stock.max_cover_days), cover);
        assert_eq!((stock.min_stock_percent, stock.max_stock_percent), percent);
    }
    // A run with too many days has only the fault of the days.
    assert_eq!(
        faults(json!({"orders_from": "generated", "days": 5_000, "warm_up_days": 0})),
        ["days must be at most 3650 together with warm_up_days"]
    );
}

#[test]
fn a_wrong_source_of_the_orders_does_not_judge_the_stock() {
    for (wrong, text) in [
        (
            "data_set",
            "orders_data_set is required with orders_from data_set",
        ),
        (
            "generatd",
            "orders_from must be one of: live, generated, data_set",
        ),
    ] {
        let mut fields = json!({"orders_from": wrong, "generated_stock": {"seed": 2}});
        assert_eq!(faults(fields.clone()), [text]);
        fields["stock_from"] = json!("none");
        let own = "generated_stock is possible only with stock_from generated";
        // The order of the faults is not a promise.
        let found: BTreeSet<_> = faults(fields).into_iter().collect();
        assert_eq!(found, [text, own].map(str::to_owned).into());
    }
}

#[test]
fn generated_orders_have_no_forecast() {
    let policies = json!([{"name": "a"}, {"name": "b", "forecast_scenario": "high"}]);
    assert_eq!(
        faults(json!({"orders_from": "generated", "policies": policies})),
        ["policies[1].forecast_scenario must be baseline, because the orders are generated"]
    );
    assert_eq!(faults(json!({"policies": policies})), [""; 0]);
}
