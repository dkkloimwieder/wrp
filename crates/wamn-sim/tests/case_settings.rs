//! Item settings, conditions and `vary` in the JSON document of a run.

use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::registry::{ChoiceValue, Mode, Place, SETTINGS, ValueType};
use sim_core::settings::{Condition, STORED_DATA};
use wamn_sim::parse_settings;

fn small() -> Value {
    json!({"start_date": "2026-01-05", "days": 10, "policies": [{"name": "base"}]})
}

/// Returns the code, the field and the message of each fault as one text.
fn faults(document: &Value) -> Vec<String> {
    let Err(error) = parse_settings(document) else {
        return Vec::new();
    };
    let rows = error.setting_faults().iter();
    rows.map(|fault| {
        let code = json!(fault.code).to_string();
        format!(
            "{} {} {}",
            code.trim_matches('"'),
            fault.field,
            fault.message
        )
    })
    .collect()
}

fn planner_events() -> Value {
    let range = json!([{"low": "1", "high": "2"}]);
    json!({"assembly_scrap_pct": range, "part_use_pct": range})
}

// Test 9 of the order.
#[test]
fn the_new_fields_with_nothing_set_are_the_same_run() {
    let plain = parse_settings(&small()).unwrap();
    assert_eq!(plain.run.conditions, [Condition::new(STORED_DATA)]);
    let mut document = small();
    document["policies"][0]["item_settings"] = json!({});
    document["conditions"] = json!([]);
    document["vary"] = json!([]);
    document["vary_combinations"] = json!(false);
    assert_eq!(parse_settings(&document).unwrap(), plain);
    document["policies"][0]["item_settings"] = json!({"safety_stock_qty": null});
    document["conditions"] = json!([{"name": STORED_DATA, "events": null, "sales_qty": null}]);
    document["vary"] = json!(null);
    document["vary_combinations"] = json!(null);
    assert_eq!(parse_settings(&document).unwrap(), plain);
}

#[test]
fn every_setting_of_a_condition_is_accepted_alone_and_in_vary() {
    let mut document = small();
    for setting in SETTINGS {
        if setting.place != Place::Conditions {
            continue;
        }
        let change = match setting.modes[0] {
            Mode::Percent => json!({"percent": "1"}),
            Mode::Set => json!({"set": 1}),
        };
        document["conditions"] = json!([{"name": "today"}, {"name": "b", setting.key: change}]);
        assert_eq!(faults(&document), Vec::<String>::new(), "{}", setting.key);
        assert!(parse_settings(&document).unwrap().run.conditions[1].keys() == [setting.key]);
    }
    // A name changes nothing, and a policy setting can be in vary.
    document["conditions"] = json!([{"name": "today"}]);
    document["vary"] =
        json!([{"place": "policy", "setting": "max_days_early", "values": [14, -1]}]);
    assert_eq!(faults(&document), Vec::<String>::new());
    document["vary"] = json!([
        {"place": "item_settings", "setting": "safety_stock_days", "values": [{"set": 5}]},
        {"place": "policy", "setting": "max_days_early", "values": [14]},
        {"place": "conditions", "setting": "transfer_days", "values": [{"set": 5}]}
    ]);
    assert_eq!(faults(&document), Vec::<String>::new());
    // A setting of the complete run has one value for all policies.
    document["vary"] = json!([{"place": "policy", "setting": "days", "values": [30]}]);
    assert_eq!(
        faults(&document),
        ["invalid_setting vary[0].setting is not a setting of policy"]
    );
}

#[test]
fn every_item_setting_is_accepted_alone_and_in_vary() {
    let mut document = small();
    document["event_variants"] = planner_events();
    for setting in SETTINGS {
        if setting.place != Place::ItemSettings {
            continue;
        }
        for mode in setting.modes {
            let change = match (mode, setting.value_type) {
                (Mode::Percent, _) => json!({"percent": "1"}),
                (Mode::Set, ValueType::Whole) => json!({"set": 1}),
                (Mode::Set, ValueType::Choice) => json!({"set": "rop"}),
                (Mode::Set, _) => json!({"set": "1"}),
            };
            document["policies"][0]["item_settings"] = json!({setting.key: change});
            document["vary"] = json!([{
                "place": "item_settings", "setting": setting.key, "group": "purchased",
                "values": [change]
            }]);
            assert_eq!(faults(&document), Vec::<String>::new(), "{}", setting.key);
        }
    }
}

#[test]
fn every_wrong_change_is_named_by_its_path() {
    let mut document = small();
    document["policies"][0]["item_settings"] = json!({
        "safety_stock": {"set": "1"},
        "safety_stock_qty": {"set": 5},
        "safety_stock_days": {"purchased": {"set": 367}, "bought": {"set": 1},
                              "finished": {"percent": "5"}},
        "order_period_days": {"set": 1.5},
        "fixed_order_qty": {"set": "1", "percent": "1"},
        "reorder_point_qty": {},
        "max_stock_qty": {"set": "1", "purchased": {"set": "1"}},
        "order_early_days": {"assembly": {"set": 3}},
        "planned_yield_pct": "90",
        "scrap_allowance_pct": {"percent": "1000.5"},
        "planning_method": {"set": "mrp"},
        "forecast_qty": {"set": "5"}
    });
    let place = "policies[0].item_settings";
    assert_eq!(
        faults(&document),
        [
            format!("invalid_setting {place}.safety_stock is not a known setting"),
            format!(
                "invalid_setting {place}.safety_stock_qty.set must be a decimal number as text, such as \"12.5\""
            ),
            format!("invalid_setting {place}.safety_stock_days.bought is not a known setting"),
            format!(
                "invalid_setting {place}.safety_stock_days.purchased.set must be from 0 to 366"
            ),
            format!(
                "unsupported_mode {place}.safety_stock_days.finished.percent supports only set"
            ),
            format!("invalid_setting {place}.order_period_days.set must be a whole number"),
            format!(
                "invalid_setting {place}.fixed_order_qty must have exactly one of set and percent"
            ),
            format!(
                "invalid_setting {place}.reorder_point_qty must have exactly one of set and percent"
            ),
            format!(
                "invalid_setting {place}.max_stock_qty must have either one change for all items or one change for each group"
            ),
            format!(
                "unsupported_mode {place}.order_early_days.assembly supports only purchased items"
            ),
            format!(
                "invalid_setting {place}.planned_yield_pct must be an object with set or percent"
            ),
            format!(
                "invalid_setting {place}.scrap_allowance_pct.percent must be from -100 to 1000"
            ),
            format!("invalid_setting {place}.planning_method.set must be one of: rop"),
            format!("unsupported_mode {place}.forecast_qty.set supports only percent"),
        ]
    );
}

#[test]
fn conditions_have_their_own_fields_and_no_groups() {
    let mut document = small();
    document["conditions"] = json!([
        {"supplier_lead_time_days": {"purchased": {"set": 5}}, "lead_time": 5},
        {"name": "b", "transfer_days": {"set": 366}, "sales_qty": {"percent": "-100"},
         "events": {}},
        "third"
    ]);
    assert_eq!(
        faults(&document),
        [
            "invalid_setting conditions[0].lead_time is not a known setting",
            "invalid_setting conditions[0].name is required",
            "invalid_setting conditions[0].supplier_lead_time_days.purchased is not a known setting",
            "invalid_setting conditions[1].events is replaced by event_variants",
            "invalid_setting conditions[1].transfer_days.set must be from 0 to 365",
            "invalid_setting conditions[1].sales_qty.percent must be from -99.9999 to 1000",
            "invalid_setting conditions[2] must be an object",
        ]
    );
    document["conditions"] = json!({});
    assert_eq!(
        faults(&document),
        ["invalid_setting conditions must be a list"]
    );
}

// Test 5 of the order.
#[test]
fn a_missing_event_is_a_fault_and_a_wrong_event_is_not_a_missing_one() {
    let mut document = small();
    document["policies"][0]["item_settings"] = json!({"planned_yield_pct": {"set": "90"}});
    let missing = "missing_event policies[0].item_settings.planned_yield_pct \
                   needs at least one variant of the event Scrap of assemblies";
    assert_eq!(faults(&document), [missing]);
    document["event_variants"] = planner_events();
    assert_eq!(faults(&document), Vec::<String>::new());
    document["event_variants"]["assembly_scrap_pct"] = json!({"low": "1"});
    assert_eq!(
        faults(&document),
        ["invalid_setting event_variants.assembly_scrap_pct must be a list"]
    );
    document["event_variants"] = json!("many");
    assert_eq!(
        faults(&document),
        ["invalid_setting event_variants must be an object"]
    );
}

#[test]
fn an_omitted_distribution_is_the_normal_one() {
    let mut document = small();
    document["event_variants"] =
        json!({"run_time_pct": [{"low": "0", "high": "5"}, {"low": "10", "high": "30"}]});
    let two = parse_settings(&document).unwrap();
    assert_eq!(two.run.event_variants.combinations(), 2);
    // An omitted distribution is the normal one.
    document["event_variants"] = json!({"run_time_pct": [{"low": "0", "high": "5"}]});
    let omitted = parse_settings(&document).unwrap();
    document["event_variants"]["run_time_pct"][0]["distribution"] = json!(null);
    assert_eq!(parse_settings(&document).unwrap(), omitted);
    document["event_variants"]["run_time_pct"][0]["distribution"] = json!("normal");
    assert_eq!(parse_settings(&document).unwrap(), omitted);
    document["event_variants"]["run_time_pct"][0]["distribution"] = json!("even");
    assert_ne!(parse_settings(&document).unwrap(), omitted);
}

#[test]
fn the_number_of_cases_is_exact_for_a_long_list() {
    let mut document = small();
    let entries = |count: usize| -> Value {
        let names = (0..count).map(|n| json!({"name": n.to_string()}));
        names.collect()
    };
    document["policies"] = entries(77);
    document["conditions"] = entries(13);
    let many = |field: &str, text: &str| {
        [format!(
            "too_many_cases {field} gives 77 policies * {text} cases. The limit is 1000."
        )]
    };
    assert_eq!(
        faults(&document),
        many("conditions", "13 conditions = 1001")
    );
    document["conditions"] = entries(20_000);
    assert_eq!(
        faults(&document),
        many("conditions", "20000 conditions = 1540000")
    );
    let variants = (0..13).map(|n| json!({"low": n.to_string(), "high": "400"}));
    document["conditions"] = json!(null);
    document["event_variants"] = json!({"run_time_pct": variants.collect::<Vec<_>>()});
    assert_eq!(
        faults(&document),
        many(
            "event_variants",
            "1 condition * 13 event combinations = 1001"
        )
    );
}

#[test]
fn vary_names_every_wrong_entry_and_value() {
    let mut document = small();
    document["vary"] = json!([
        {"place": "item_settings", "setting": "safety_stock_days", "group": "purchased",
         "values": [{"set": 5}, null, {"set": 400}, {"percent": "5"}, 7]},
        {"place": "policy", "setting": "max_days_early", "group": "purchased",
         "values": [14, null, -2, "x"]},
        {"place": "policy", "setting": "capacity_limit_pct", "values": ["85", "101", 90]},
        {"place": "policy", "setting": "forecast_scenario", "values": ["", "high"]},
        {"place": "conditions", "setting": "events", "values": [null]},
        {"place": "conditions", "setting": "safety_stock_qty", "values": [null]},
        {"place": "item_settings", "setting": "order_early_days", "group": "finished",
         "values": []},
        {"place": "stock", "setting": "x", "values": [1]},
        {"values": 5, "value": 5},
        3,
        {"place": "conditions", "setting": "sales_qty",
         "values": [{"set": "5"}, {"percent": "-100"}, {"percent": "20"}, null]},
        {"place": "conditions", "setting": "sales_known_days",
         "values": [{"set": 3651}, {"percent": "5"}, {"set": 30}]}
    ]);
    assert_eq!(
        faults(&document),
        [
            "invalid_setting vary[0].values[2].set must be from 0 to 366",
            "unsupported_mode vary[0].values[3].percent supports only set",
            "invalid_setting vary[0].values[4] must be an object with set or percent",
            "invalid_setting vary[1].group is possible only for item_settings",
            "invalid_setting vary[1].values[1] must not be null, because a policy setting has no stored value",
            "invalid_setting vary[1].values[2] must be at least -1",
            "invalid_setting vary[1].values[3] must be a whole number",
            "invalid_setting vary[2].values[1] must be from 1 to 100",
            "invalid_setting vary[2].values[2] must be a decimal number as text, such as \"12.5\"",
            "invalid_setting vary[3].values[0] must not be empty",
            "invalid_setting vary[4].setting is not a setting of conditions",
            "invalid_setting vary[5].setting is not a setting of conditions",
            "unsupported_mode vary[6].group supports only purchased items",
            "invalid_setting vary[6].values must have from 1 to 999 values",
            "invalid_setting vary[7].place must be one of: policy, item_settings, conditions",
            "invalid_setting vary[8].value is not a known setting",
            "invalid_setting vary[8].place is required",
            "invalid_setting vary[8].setting is required",
            "invalid_setting vary[9] must be an object",
            "unsupported_mode vary[10].values[0].set supports only percent",
            "invalid_setting vary[10].values[1].percent must be from -99.9999 to 1000",
            "invalid_setting vary[11].values[0].set must be from 0 to 3650",
            "unsupported_mode vary[11].values[1].percent supports only set",
        ]
    );
}

#[test]
fn vary_has_limits_for_its_entries_values_and_combinations() {
    let entry = |setting: &str, count: usize| json!({"place": "policy", "setting": setting, "values": vec![1; count]});
    let found = |vary: Value, combinations: bool| {
        let mut document = small();
        document["vary"] = vary;
        document["vary_combinations"] = json!(combinations);
        faults(&document)
    };
    let one = || entry("replan_days", 999);
    let two = || json!([one(), entry("max_days_early", 1)]);
    assert_eq!(found(json!([one()]), false), Vec::<String>::new());
    assert_eq!(found(two(), true), Vec::<String>::new());
    assert_eq!(
        found(json!([entry("replan_days", 1000)]), false),
        ["invalid_setting vary[0].values must have from 1 to 999 values"]
    );
    let pair = "invalid_setting vary_combinations needs exactly 2 entries in vary";
    assert_eq!(found(json!([one()]), true), [pair]);
    assert_eq!(found(json!(null), true), [pair]);
    assert_eq!(
        found(json!([one(), one()]), false),
        ["invalid_setting vary[1].setting must differ from every other entry with this group"]
    );
    let groups = json!(["purchased", "assembly"].map(|group| json!({
        "place": "item_settings", "setting": "safety_stock_days", "group": group,
        "values": [{"set": 5}]
    })));
    assert_eq!(found(groups, true), Vec::<String>::new());
    let many = found(json!(vec![one(); 30]), false);
    assert_eq!(many.len(), 20);
    assert_eq!(many[0], "invalid_setting vary must have at most 20 entries");
    assert_eq!(
        found(json!({}), false),
        ["invalid_setting vary must be a list"]
    );
}

/// Fields of the start in which this value keeps all other rules.
fn start_with(place: Place, key: &str, value: Value) -> Value {
    let mut orders = json!({
        "orders": 100_000, "lines_per_order": 1, "items": 1, "min_levels": 1,
        "sales_days": 4_382, "seed": 1
    });
    let mut stock = json!({
        "cover_lead_time": true, "min_cover_days": 0, "max_cover_days": 3_650,
        "min_stock_percent": 0, "max_stock_percent": 1_000, "empty_items_percent": 0, "seed": 1
    });
    if ["min_qty", "max_qty"].contains(&key) {
        (orders["min_qty"], orders["max_qty"]) = (value.clone(), value.clone());
    } else {
        orders["load_percent"] = json!(80);
    }
    if ["peak_day", "peak_length_days"].contains(&key)
        || key == "peak_percent" && value.as_i64() > Some(100)
    {
        orders["peak_percent"] = json!(160);
        (orders["peak_day"], orders["peak_length_days"]) = (json!(0), json!(42));
    }
    let mut fields = json!({"orders_from": "generated", "stock_from": "generated"});
    match place {
        Place::GeneratedOrders => {
            if key == "lines_per_order" {
                orders["items"] = value.clone();
            }
            orders[key] = value;
        }
        Place::GeneratedStock => stock[key] = value,
        _ => {
            if key == "orders_from" && value != "generated" {
                orders = Value::Null;
            }
            if key == "stock_from" && value != "generated" {
                stock = Value::Null;
            }
            if value == "data_set" {
                let id = "00000000-0000-0000-0000-000000000001";
                fields[key.replace("_from", "_data_set")] = json!({"id": id});
            }
            fields[key] = value;
        }
    }
    fields["generated_orders"] = orders;
    fields["generated_stock"] = stock;
    fields
}

/// The document with one value of a setting. All other rules are kept.
fn document_with(place: Place, key: &str, value: Value) -> Value {
    let mut document = small();
    document["event_variants"] = planner_events();
    match place {
        Place::Policy => {
            if ["replan_days", "schedule_days"].contains(&key) {
                document["policies"][0]["display_horizon_days"] = value.clone();
                document["policies"][0]["replan_days"] = value.clone();
            }
            document["policies"][0][key] = value;
        }
        Place::ItemSettings => document["policies"][0]["item_settings"] = json!({key: value}),
        Place::Conditions => document["conditions"] = json!([{"name": "today", key: value}]),
        Place::EventVariants => unreachable!("an event has its own list"),
        Place::Run | Place::GeneratedOrders | Place::GeneratedStock => {
            let fields = start_with(place, key, value);
            for (name, value) in fields.as_object().into_iter().flatten() {
                document[name] = value.clone();
            }
        }
    }
    document
}

#[test]
fn the_reader_has_the_limits_of_the_settings_list() {
    let mut tested = 0;
    for setting in SETTINGS {
        let plain = setting.modes.is_empty();
        let modes = if plain {
            &[Mode::Set][..]
        } else {
            setting.modes
        };
        for mode in modes {
            let (min, max, places) = match mode {
                Mode::Set => (setting.min, setting.max, setting.decimal_places),
                Mode::Percent => (setting.percent_min, setting.percent_max, Some(4)),
            };
            let whole = *mode == Mode::Set && setting.value_type == ValueType::Whole;
            let json = |number: Decimal| {
                let value = if whole {
                    json!(i64::try_from(number).unwrap())
                } else {
                    json!(number.to_string())
                };
                if plain {
                    value
                } else {
                    json!({mode.key(): value})
                }
            };
            let valid = |number: Decimal| {
                let found = faults(&document_with(setting.place, setting.key, json(number)));
                // A long horizon can pass the last date, which depends on the start.
                let own = found.iter().all(|text| text.contains("goes past"));
                // All policies have the same start.
                if !setting.vary {
                    return own;
                }
                // The same value in vary has the same rule.
                let mut document = small();
                document["vary"] = json!([{
                    "place": setting.place, "setting": setting.key, "values": [json(number)]
                }]);
                assert_eq!(
                    faults(&document).is_empty(),
                    own,
                    "{} {number}",
                    setting.key
                );
                own
            };
            let step = Decimal::new(1, places.unwrap_or(6));
            for (limit, next) in [(min, -step), (max, step)] {
                if let Some(limit) = limit {
                    assert!(valid(limit), "{} {limit}", setting.key);
                    assert!(!valid(limit + next), "{} {limit} {next}", setting.key);
                    tested += 1;
                }
            }
        }
    }
    assert!(tested > 40, "{tested} limits");
}

#[test]
fn the_reader_accepts_each_choice_of_the_settings_list() {
    let mut accepted = Vec::new();
    for setting in SETTINGS {
        for choice in setting.choices.into_iter().flatten() {
            let value = match setting.modes.is_empty() {
                true => json!(choice.value),
                false => json!({"set": choice.value}),
            };
            let document = document_with(setting.place, setting.key, value.clone());
            assert_eq!(faults(&document), [""; 0], "{} {value}", setting.key);
            let mut document = small();
            document["vary"] = json!([{
                "place": setting.place, "setting": setting.key, "values": [value]
            }]);
            let found = faults(&document);
            assert_eq!(found.is_empty(), setting.vary, "{} {value}", setting.key);
            accepted.push((setting.key, choice.value));
        }
    }
    let latest_start = ChoiceValue::Text("latest_start");
    assert!(accepted.contains(&("priority_policy", latest_start)));
}

#[test]
fn a_wrong_value_hides_only_the_missing_event_of_its_own_list() {
    let mut document = small();
    document["policies"][0]["item_settings"] = json!({"planned_yield_pct": {"set": "95"}});
    let missing = "missing_event policies[0].item_settings.planned_yield_pct \
                   needs at least one variant of the event Scrap of assemblies";
    for run_time in [
        json!([{"low": 1, "high": "5"}]),
        json!([{"low": "1", "high": "5", "distribution": "x"}]),
        json!({}),
    ] {
        document["event_variants"] = json!({"run_time_pct": run_time});
        let found = faults(&document);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[1], missing);
    }
    // Nobody knows whether these lists have a variant.
    for events in [json!("many"), json!({"assembly_scrap_pct": "many"})] {
        document["event_variants"] = events;
        assert_eq!(faults(&document).len(), 1);
    }
}

#[test]
fn a_wrong_distribution_does_not_hide_the_order_of_the_range() {
    let range = json!({"low": "9", "high": "5", "distribution": "x"});
    let late = json!({"percent": "1", "days": {"low": "9", "high": "5"}, "distribution": "x"});
    let mut document = small();
    document["event_variants"] = json!({
        "setup_time_pct": [range], "run_time_pct": [range], "part_use_pct": [range],
        "assembly_scrap_pct": [range], "late_purchases": [late], "late_transfers": [late],
        "station_stops": [{"mean_open_hours": "1", "repair_hours": {"low": "9", "high": "5"},
                           "distribution": "x"}]
    });
    let ending = |found: &[String], text: &str| found.iter().filter(|f| f.ends_with(text)).count();
    let found = faults(&document);
    assert_eq!(ending(&found, "must be one of: normal, even, long_tail"), 7);
    assert_eq!(ending(&found, "low must not be above high"), 7);
    assert_eq!(found.len(), 14);

    // A wrong end has no order. Equal variants need a known distribution.
    let one = json!({"low": "1", "high": "5"});
    let other = json!({"low": "1", "high": "5", "distribution": "x"});
    document["event_variants"] = json!({"run_time_pct": [{"low": 9, "high": "-5"}, one, other], "late_transfers": [
        {"percent": "1", "days": {"low": 9, "high": "-1"}}
    ]});
    let found = faults(&document);
    assert_eq!(ending(&found, "low must not be above high"), 0, "{found:?}");
    assert_eq!(
        found.iter().filter(|f| f.contains("is equal to")).count(),
        0
    );
}
