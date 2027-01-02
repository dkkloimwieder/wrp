//! The JSON document of a run and its faults.

use serde_json::{Value, json};
use sim_core::settings::{
    CombineDays, DEFAULT_PRIORITY_RULE, EventVariants, GeneratedOrders, GeneratedStock,
    ItemSettings, OrdersFrom, Policy, StartPreset,
};
use wamn_sim::{SimulationSettings, parse_settings, processors};

fn faults(document: &Value) -> Vec<String> {
    match parse_settings(document) {
        Ok(_) => Vec::new(),
        Err(error) => {
            assert!(error.is_invalid_settings(), "{error}");
            let rows = error.setting_faults().iter();
            rows.map(|fault| format!("{} {}", fault.field, fault.message))
                .collect()
        }
    }
}

fn small() -> Value {
    json!({"start_date": "2026-01-05", "days": 10, "policies": [{"name": "base"}]})
}

#[test]
fn both_example_files_are_valid_and_say_that_their_numbers_are_invented() {
    let read = |text: &str| -> SimulationSettings {
        parse_settings(&serde_json::from_str(text).unwrap()).unwrap()
    };
    let quiet = read(include_str!("../examples/no-events.json"));
    let random = read(include_str!("../examples/events.json"));
    for settings in [&quiet, &random] {
        let note = settings.note.as_deref().unwrap();
        assert!(note.starts_with("The numbers are invented."), "{note}");
    }
    assert_eq!(quiet.run.event_variants, EventVariants::default());
    assert_eq!(quiet.run.trials, 1);
    let events = serde_json::to_value(random.run.event_variants).unwrap();
    let range =
        |low: &str, high: &str| json!([{"low": low, "high": high, "distribution": "normal"}]);
    let late = |percent: &str, high: &str| json!([{"percent": percent, "days": {"low": "1", "high": high}, "distribution": "long_tail"}]);
    assert_eq!(
        events,
        json!({
            "setup_time_pct": range("-20", "50"),
            "run_time_pct": range("-10", "25"),
            "variable_consumption_pct": range("0", "4"),
            "random_scrap_pct": range("-2", "2"),
            "late_purchases": late("20", "15"),
            "late_transfers": late("10", "5"),
            "station_stops": [{
                "mean_open_hours": "200", "repair_hours": {"low": "1", "high": "24"},
                "distribution": "long_tail"
            }],
            "vendor_performance": [], "vendor_outages": []
        })
    );
    // The planned loss is the mean of the scrap and of the part use.
    let planned = json!({
        "operation_yield_pct": {"set": "99"},
        "component_yield_pct": {"set": "98"},
        "order_early_days": {"purchased": {"set": 5}}
    });
    let [base, combined, plain] = &random.run.policies[..] else {
        unreachable!("the file has three policies");
    };
    for policy in [base, combined] {
        let items = serde_json::to_value(&policy.item_settings).unwrap();
        assert_eq!(items, planned, "{}", policy.name);
    }
    // The third policy shows the effect of the three values, so nothing else differs.
    let without_items = |policy: &Policy| Policy {
        item_settings: ItemSettings::default(),
        ..policy.clone()
    };
    let renamed = Policy {
        name: plain.name.clone(),
        ..without_items(base)
    };
    assert_eq!((plain.name.as_str(), plain), ("no planned loss", &renamed));
    // The other file has no events, so it cannot plan a loss. Only this, the events and the
    // trials differ in the first two policies.
    let expected = [without_items(base), without_items(combined)];
    assert_eq!(quiet.run.policies, expected);
}

#[test]
fn the_generated_example_needs_only_a_catalog() {
    let text = include_str!("../examples/generated.json");
    let settings = parse_settings(&serde_json::from_str(text).unwrap()).unwrap();
    let note = settings.note.as_deref().unwrap();
    assert!(note.starts_with("The numbers are invented."), "{note}");
    let run = settings.run;
    assert_eq!(run.orders_from, OrdersFrom::Generated);
    // Each written value is the one of the preset, so the file shows only the names.
    let preset = StartPreset::Steady;
    assert_eq!(run.generated_orders, Some(GeneratedOrders::new(preset, 90)));
    assert_eq!(run.generated_stock, Some(GeneratedStock::default()));
}

#[test]
fn the_example_files_use_the_default_priority_rule() {
    for text in [
        include_str!("../examples/no-events.json"),
        include_str!("../examples/events.json"),
    ] {
        let document: Value = serde_json::from_str(text).unwrap();
        for policy in document["policies"].as_array().unwrap() {
            assert_eq!(policy.get("priority_policy"), None, "{}", policy["name"]);
        }
        let settings = parse_settings(&document).unwrap();
        for policy in settings.run.policies {
            assert_eq!(policy.priority_policy, DEFAULT_PRIORITY_RULE);
        }
    }
}

#[test]
fn null_and_an_omitted_value_mean_the_default() {
    let omitted = parse_settings(&small()).unwrap();
    let explicit = json!({
        "note": null, "start_date": "2026-01-05", "warm_up_days": null, "days": 10,
        "max_extra_days": null, "trials": null, "seed": null, "threads": null, "events": null,
        "event_variants": null,
        "policies": [{
            "name": "base", "replan_days": null, "schedule_days": null, "release_days": null,
            "released_work_dates": null, "allow_short_production": null,
            "display_horizon_days": null,
            "combine_days": null, "plan_capacity": null, "capacity_limit_pct": null,
            "capacity_buffer_days": null, "max_days_early": null, "material_scope": null,
            "priority_policy": null, "forecast_scenario": null, "item_settings": null
        }],
        "conditions": null, "vary": null, "vary_combinations": null, "start_preset": null,
        "orders_from": null, "stock_from": null, "generated_orders": null,
        "generated_stock": null, "orders_data_set": null, "stock_data_set": null
    });
    assert_eq!(parse_settings(&explicit).unwrap(), omitted);
    let run = omitted.run;
    assert_eq!((run.trials, run.seed), (1, 0));
    assert_eq!(run.max_extra_days, 180);
    // The start calculates the warm-up, but only if the user names none.
    assert!(omitted.warm_up_omitted);
    let mut document = small();
    document["warm_up_days"] = json!(0);
    assert!(!parse_settings(&document).unwrap().warm_up_omitted);
    let days = document.as_object_mut().unwrap().remove("days");
    assert_eq!(days, Some(json!(10)));
    assert_eq!(parse_settings(&document).unwrap().run.days, 90);
    assert_eq!(run.policies[0].display_horizon_days, 180);
    let mut document = small();
    document["event_variants"] = json!({"late_purchases": null, "run_time_pct": []});
    assert_eq!(faults(&document), Vec::<String>::new());
}

// Old clients still send the setting, and the settings of old runs have it.
#[test]
fn the_old_setting_stock_items_has_no_effect() {
    let without = parse_settings(&small()).unwrap();
    for items in [
        json!(["A20", "A21", "A20"]),
        json!([]),
        Value::Null,
        json!("A20"),
        json!([7]),
        json!(vec!["A20"; 1_000]),
    ] {
        let mut document = small();
        document["stock_items"] = items;
        assert_eq!(parse_settings(&document).unwrap(), without);
    }
}

#[test]
fn combined_days_are_a_number_or_the_word_item() {
    let read = |value: Value| {
        let mut document = small();
        document["policies"][0]["combine_days"] = value;
        parse_settings(&document).map(|settings| settings.run.policies[0].combine_days)
    };
    assert_eq!(read(json!(0)).unwrap(), Some(CombineDays::Days(0)));
    assert_eq!(read(json!("item")).unwrap(), Some(CombineDays::Item));
    for wrong in [json!("7"), json!(-1), json!(1.5), json!(2_147_483_648_i64)] {
        assert_eq!(
            read(wrong).unwrap_err().setting_faults()[0].message,
            "must be a whole number from 0 to 2147483647, or the text \"item\""
        );
    }
}

#[test]
fn the_intervals_and_the_release_name_their_fault_once() {
    let with = |fields: Value| {
        let mut document = small();
        for (key, value) in fields.as_object().unwrap() {
            document["policies"][0][key] = value.clone();
        }
        faults(&document)
    };
    let none = Vec::<String>::new();
    assert_eq!(
        with(json!({"replan_days": 7, "release_days": 5})),
        ["policies[0].release_days must be 0 or at least Days between MRP runs"]
    );
    // An omitted interval of the MRP runs is one day.
    assert_eq!(
        with(json!({"schedule_days": 2})),
        ["policies[0].schedule_days must be at most Days between MRP runs"]
    );
    // An omitted release window fits each interval.
    assert_eq!(with(json!({"replan_days": 30})), none);
    let valid = json!({"replan_days": 7, "schedule_days": 7, "release_days": 0,
                       "released_work_dates": "schedule"});
    assert_eq!(with(valid), none);
    assert_eq!(
        with(
            json!({"schedule_days": 0, "release_days": -1, "released_work_dates": "late",
                    "allow_short_production": "yes"})
        ),
        [
            "policies[0].schedule_days must be at least 1",
            "policies[0].release_days must be at least 0",
            "policies[0].released_work_dates must be one of: planned, schedule",
            "policies[0].allow_short_production must be true or false",
        ]
    );
    // Nobody can compare a value with a wrong interval.
    assert_eq!(
        with(json!({"replan_days": "7", "schedule_days": 7, "release_days": 5})),
        ["policies[0].replan_days must be a whole number"]
    );
}

#[test]
fn wrong_types_and_wrong_values_are_reported_together() {
    let document = json!({
        "note": 5,
        "start_date": "05.01.2026",
        "days": 0,
        "max_extra_days": -1,
        "trials": 1.5,
        "seed": -1,
        "colour": "red",
        "policies": [
            {"name": "base", "capacity_limit_pct": 90, "replan_days": 0},
            {"name": "base", "max_days_early": -2, "material_scope": "job",
             "plan_capacity": "yes", "capacity_limit_pct": "101"},
            {"replan": 1},
            "third"
        ],
        "event_variants": {
            "run_time_pct": [{"low": "2", "high": "x"}, {"low": "2", "high": "1"}],
            "setup_time_pct": [{"low": "2", "high": "3", "likely": "2"}],
            "late_purchases": [{"percent": "120", "days": {"low": "1"}, "distribution": "flat"}],
            "random_scrap_pct": [{"low": "4", "high": "3"}, {"low": "1", "high": "2"},
                                   {"low": "1.0", "high": "2.0"}],
            "late_transfers": {"percent": "5"},
            "run_time_factor": {}
        },
        "events": {}
    });
    assert_eq!(
        faults(&document),
        [
            "colour is not a known setting",
            "note must be text",
            "start_date must be a date such as 2026-01-05",
            "days must be at least 1",
            "max_extra_days must be at least 0",
            "trials must be a whole number",
            "seed must be at least 0",
            "policies[0].replan_days must be at least 1",
            "policies[0].capacity_limit_pct must be a decimal number as text, such as \"12.5\"",
            "policies[1].plan_capacity must be true or false",
            "policies[1].max_days_early must be at least -1",
            "policies[1].material_scope must be one of: operation, order",
            "policies[2].replan is not a known setting",
            "policies[2].name is required",
            "policies[3] must be an object",
            "events is replaced by event_variants",
            "event_variants.run_time_factor is not a known setting",
            "event_variants.setup_time_pct[0].likely is not a known setting",
            "event_variants.run_time_pct[0].high must be a decimal number as text, such as \"12.5\"",
            "event_variants.late_purchases[0].days.high is required",
            "event_variants.late_purchases[0].distribution must be one of: normal, even, long_tail",
            "event_variants.late_transfers must be a list",
            // The rules for the values come last.
            "policies[1].name must differ from every other name",
            "policies[1].capacity_limit_pct must be from 1 to 100",
            "event_variants.run_time_pct[1] low must not be above high",
            "event_variants.random_scrap_pct[0] low must not be above high",
            "event_variants.random_scrap_pct[2] is equal to variant 2",
            "event_variants.late_purchases[0].percent must be from 0 to 100",
        ]
    );
}

#[test]
fn a_wrong_type_never_hides_the_number_of_policies() {
    let mut document = small();
    let policies: Vec<_> = (0..1001).map(|n| json!({"name": n})).collect();
    document["policies"] = json!(policies);
    let found = faults(&document);
    assert_eq!(found.len(), 1002);
    assert_eq!(found[1001], "policies must have from 1 to 1000 entries");
}

#[test]
fn a_very_long_list_of_policies_gives_a_short_answer() {
    let mut document = small();
    document["policies"] = json!(vec![json!({}); 20_000]);
    let found = faults(&document);
    assert_eq!(found.len(), 1002);
    assert_eq!(found[1000], "policies[1000].name is required");
    assert_eq!(found[1001], "policies must have from 1 to 1000 entries");
}

#[test]
fn the_database_can_store_every_accepted_date_and_text() {
    let mut document = small();
    for date in ["0001-01-01", "9999-12-31"] {
        document["start_date"] = json!(date);
        assert_eq!(faults(&document), Vec::<String>::new(), "{date}");
    }
    for date in ["-9999-01-01", "0000-01-01", "+10000-01-01", "2026-1-5"] {
        document["start_date"] = json!(date);
        assert_eq!(
            faults(&document),
            ["start_date must be a date such as 2026-01-05"],
            "{date}"
        );
    }
    let mut document = small();
    document["note"] = json!("a\u{0}b");
    document["policies"][0]["name"] = json!("\u{0}");
    document["policies"][0]["forecast_scenario"] = json!("a\u{0}b");
    assert_eq!(
        faults(&document),
        [
            "note must not contain a null character",
            "policies[0].name must not contain a null character",
            "policies[0].forecast_scenario must not contain a null character",
        ]
    );
}

#[test]
fn required_values_limits_and_the_document_itself_are_checked() {
    assert_eq!(
        faults(&json!({})),
        ["start_date is required", "policies is required"]
    );
    for document in [json!([]), json!(null), json!("x")] {
        assert_eq!(faults(&document), ["settings must be a JSON object"]);
    }
    let mut document = small();
    document["note"] = json!("ü".repeat(500));
    assert_eq!(faults(&document), Vec::<String>::new());
    document["note"] = json!("ü".repeat(501));
    assert_eq!(faults(&document), ["note must have at most 500 characters"]);

    let mut document = small();
    document["threads"] = json!(processors());
    assert_eq!(faults(&document), Vec::<String>::new());
    document["threads"] = json!(processors() + 1);
    assert_eq!(faults(&document).len(), 1);
    document["threads"] = json!(4_294_967_296_i64);
    assert_eq!(faults(&document), ["threads must be at most 2147483647"]);
    document["threads"] = json!(u64::MAX);
    assert_eq!(faults(&document), ["threads must be at most 2147483647"]);
    // The number of days before a wrong value must not become a second fault.
    let mut document = small();
    document["days"] = json!(3650);
    document["warm_up_days"] = json!("none");
    assert_eq!(faults(&document), ["warm_up_days must be a whole number"]);
}

#[test]
fn a_wrong_number_does_not_make_two_variants_equal() {
    let mut document = small();
    // The placeholder of the wrong number is zero.
    document["event_variants"] = json!({"run_time_pct": [
        {"low": "0", "high": "x"}, {"low": "0", "high": "0"}, {"low": "3", "high": "2"}
    ]});
    assert_eq!(
        faults(&document),
        [
            "event_variants.run_time_pct[0].high must be a decimal number as text, such as \"12.5\"",
            "event_variants.run_time_pct[2] low must not be above high",
        ]
    );
}

#[test]
fn the_reader_keeps_every_item_of_a_large_policy() {
    let mut document = small();
    let items = (1..=10_000).map(|n| {
        json!({"item": n.to_string(), "site": "site", "safety_stock_qty": {"set": n.to_string()}})
    });
    document["policies"][0]["item_settings"] = json!({"items": items.collect::<Vec<_>>()});
    let parsed = parse_settings(&document).unwrap();
    assert_eq!(parsed.run.policies[0].item_settings.items.len(), 10_000);
}
