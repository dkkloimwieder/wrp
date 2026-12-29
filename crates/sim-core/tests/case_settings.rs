//! Item settings of a policy, conditions and the list of all settings.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::collections::BTreeSet;

use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::fixture::settings;
use sim_core::registry::{
    self, DefaultValue, EVENTS, Mode, Place, SETTINGS, Setting, ValueType, setting,
};
use sim_core::settings::{
    ByGroup, Change, Condition, Distribution, EventKey, EventVariants, FaultCode, GeneratedOrders,
    GeneratedStock, ItemGroup, ItemSettings, LateVariant, OutageVariant, PlanningChoice, Policy,
    Range, ReleasedWorkDates, RunSettings, STORED_DATA, StartPreset, StopVariant,
};

fn number(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// Reads a run with this first policy and these other fields.
fn read(policy: Value, other: Value) -> Result<RunSettings, String> {
    let mut document = json!({"start_date": "2026-01-05", "days": 10, "policies": [policy]});
    for (name, value) in other.as_object().unwrap() {
        document[name] = value.clone();
    }
    serde_json::from_value(document).map_err(|error| error.to_string())
}

fn with_items(items: Value) -> Result<RunSettings, String> {
    read(json!({"name": "base", "item_settings": items}), json!({}))
}

/// Returns the code, the path and the message of each fault.
fn faults(run: &RunSettings) -> Vec<(FaultCode, String, String)> {
    let Err(error) = run.validate(8) else {
        return Vec::new();
    };
    let rows = error.setting_faults().iter();
    rows.map(|fault| (fault.code, fault.field.clone(), fault.message.clone()))
        .collect()
}

fn fault(code: FaultCode, field: &str, message: &str) -> (FaultCode, String, String) {
    (code, field.into(), message.into())
}

fn planner_events() -> Value {
    let range = json!([{"low": "1", "high": "2"}]);
    json!({"assembly_scrap_pct": range, "part_use_pct": range})
}

// ---- JSON ----

#[test]
fn every_mode_has_its_own_json() {
    let document = json!({
        "safety_stock_qty": {"percent": "-20"},
        "order_period_days": {"set": 10},
        "fixed_order_qty": {"purchased": {"set": "2.5"}, "finished": {"percent": "20"}},
        "planning_method": {"set": "rop"}
    });
    let run = with_items(document.clone()).unwrap();
    let items = &run.policies[0].item_settings;
    let expected = ItemSettings {
        safety_stock_qty: Some(ByGroup::All(Change::Percent(number("-20")))),
        order_period_days: Some(ByGroup::All(Change::Set(10))),
        fixed_order_qty: Some(ByGroup::Groups {
            purchased: Some(Change::Set(number("2.5"))),
            assembly: None,
            finished: Some(Change::Percent(number("20"))),
        }),
        planning_method: Some(ByGroup::All(Change::Set(PlanningChoice::Rop))),
        ..ItemSettings::default()
    };
    assert_eq!(*items, expected);
    assert_eq!(faults(&run), []);
    assert_eq!(serde_json::to_value(items).unwrap(), document);
    let quantity = items.fixed_order_qty.as_ref().unwrap();
    assert_eq!(quantity.get(ItemGroup::Assembly), None);
    let period = items.order_period_days.as_ref().unwrap();
    assert_eq!(period.get(ItemGroup::Assembly), Some(&Change::Set(10)));
}

#[test]
fn a_change_of_the_wrong_form_is_not_read() {
    for items in [
        json!({"safety_stock_qty": {}}),
        json!({"safety_stock_qty": {"set": "1", "percent": "1"}}),
        json!({"safety_stock_qty": {"set": "1", "purchased": {"set": "1"}}}),
        json!({"safety_stock_qty": {"bought": {"set": "1"}}}),
        json!({"safety_stock_qty": {"purchased": {"purchased": {"set": "1"}}}}),
        // A decimal is text, and a number of days is a whole number.
        json!({"safety_stock_qty": {"set": 1}}),
        json!({"safety_stock_qty": {"percent": 1}}),
        json!({"safety_stock_days": {"set": "1"}}),
        json!({"safety_stock_days": {"set": 1.5}}),
        json!({"planning_method": {"set": "mrp"}}),
        json!({"safety_stock": {"set": "1"}}),
    ] {
        assert!(with_items(items.clone()).is_err(), "{items}");
    }
}

#[test]
fn an_omitted_list_of_conditions_is_the_stored_data() {
    let base = || json!({"name": "base"});
    let omitted = read(base(), json!({})).unwrap();
    assert_eq!(omitted.conditions, [Condition::new(STORED_DATA)]);
    assert_eq!(read(base(), json!({"conditions": []})).unwrap(), omitted);
    assert!(omitted.policies[0].item_settings.is_empty());
    let explicit = read(
        json!({"name": "base", "item_settings": {}}),
        json!({"conditions": [{"name": "stored data"}]}),
    );
    assert_eq!(explicit.unwrap(), omitted);
}

#[test]
fn a_condition_has_its_changes() {
    let conditions = json!([
        {"name": "today"},
        {"name": "slow", "supplier_lead_time_days": {"percent": "20"}, "transfer_days": {"set": 3},
         "setup_time": {"percent": "-10"}, "sales_qty": {"percent": "5"},
         "sales_known_days": {"set": 30}}
    ]);
    let run = read(json!({"name": "base"}), json!({"conditions": conditions})).unwrap();
    assert_eq!(faults(&run), []);
    let slow = &run.conditions[1];
    assert_eq!(
        slow.supplier_lead_time_days,
        Some(Change::Percent(number("20")))
    );
    assert_eq!(slow.transfer_days, Some(Change::Set(3)));
    assert_eq!(serde_json::to_value(&run.conditions).unwrap(), conditions);
}

// ---- Rules ----

#[test]
fn a_change_needs_a_known_mode_a_known_group_and_a_value_in_its_limits() {
    use FaultCode::{InvalidSetting, UnsupportedMode};
    let run = with_items(json!({
        "safety_stock_qty": {"assembly": {"set": "-1"}},
        "safety_stock_days": {"purchased": {"set": 367}, "finished": {"percent": "5"}},
        "fixed_order_qty": {"set": "0"},
        "reorder_point_qty": {"set": "0.0000001"},
        "max_stock_qty": {"percent": "-100"},
        "order_early_days": {"assembly": {"set": 3}},
        "forecast_qty": {"set": "5"}
    }));
    let place = |rest: &str| format!("policies[0].item_settings.{rest}");
    assert_eq!(
        faults(&run.unwrap()),
        [
            fault(
                InvalidSetting,
                &place("safety_stock_qty.assembly.set"),
                "must be at least 0"
            ),
            fault(
                InvalidSetting,
                &place("safety_stock_days.purchased.set"),
                "must be from 0 to 366"
            ),
            fault(
                UnsupportedMode,
                &place("safety_stock_days.finished.percent"),
                "supports only set"
            ),
            fault(
                InvalidSetting,
                &place("fixed_order_qty.set"),
                "must be at least 0.000001"
            ),
            fault(
                InvalidSetting,
                &place("reorder_point_qty.set"),
                "must have at most 6 decimal places"
            ),
            fault(
                InvalidSetting,
                &place("max_stock_qty.percent"),
                "must be from -99.9999 to 1000"
            ),
            fault(
                UnsupportedMode,
                &place("order_early_days.assembly"),
                "supports only purchased items"
            ),
            fault(
                UnsupportedMode,
                &place("forecast_qty.set"),
                "supports only percent"
            ),
        ]
    );
}

#[test]
fn conditions_have_names_and_limits() {
    use FaultCode::{InvalidSetting, UnsupportedMode};
    let mut run = settings(10, &["base"]);
    run.conditions = [" ", "a", "a"].map(Condition::new).to_vec();
    run.conditions[1].sales_qty = Some(Change::Percent(number("-100")));
    run.conditions[1].setup_time = Some(Change::Set(number("5")));
    run.conditions[2].transfer_days = Some(Change::Set(366));
    assert_eq!(
        faults(&run),
        [
            fault(InvalidSetting, "conditions[0].name", "must not be empty"),
            fault(
                UnsupportedMode,
                "conditions[1].setup_time.set",
                "supports only percent"
            ),
            fault(
                InvalidSetting,
                "conditions[1].sales_qty.percent",
                "must be from -99.9999 to 1000"
            ),
            fault(
                InvalidSetting,
                "conditions[2].name",
                "must differ from every other name"
            ),
            fault(
                InvalidSetting,
                "conditions[2].transfer_days.set",
                "must be from 0 to 365"
            ),
        ]
    );
    run.conditions.clear();
    let empty = fault(InvalidSetting, "conditions", "must have at least 1 entry");
    assert_eq!(faults(&run), [empty]);
}

#[test]
fn the_two_forms_of_the_safety_stock_exclude_each_other_for_each_group() {
    let found = |quantity: Value, days: Value| {
        let run = with_items(json!({"safety_stock_qty": quantity, "safety_stock_days": days}));
        faults(&run.unwrap())
    };
    let all = json!({"set": 5});
    let bought = json!({"purchased": {"set": 5}});
    let made = json!({"assembly": {"percent": "5"}, "finished": {"percent": "5"}});
    assert_eq!(found(made.clone(), bought.clone()), []);
    let conflict = |field: &str, groups: &str| {
        fault(
            FaultCode::ConflictingSettings,
            &format!("policies[0].item_settings.{field}"),
            &format!("cannot be used together with Safety stock for {groups}"),
        )
    };
    assert_eq!(
        found(json!({"percent": "5"}), bought),
        [conflict("safety_stock_days.purchased", "purchased items")]
    );
    assert_eq!(
        found(made, all),
        [conflict(
            "safety_stock_days",
            "assemblies and finished items"
        )]
    );
}

// Test 5 of the order.
#[test]
fn planned_scrap_needs_a_variant_of_its_event() {
    let items =
        json!({"planned_yield_pct": {"set": "90"}, "scrap_allowance_pct": {"percent": "10"}});
    let policy = || json!({"name": "base", "item_settings": items});
    let missing = |field: &str, label: &str| {
        fault(
            FaultCode::MissingEvent,
            &format!("policies[0].item_settings.{field}"),
            &format!("needs at least one variant of the event {label}"),
        )
    };
    let run = |events: Value| faults(&read(policy(), json!({"event_variants": events})).unwrap());
    assert_eq!(
        run(json!({"part_use_pct": []})),
        [
            missing("planned_yield_pct", "Scrap of assemblies"),
            missing("scrap_allowance_pct", "Random use of parts"),
        ]
    );
    assert_eq!(run(planner_events()), []);
}

#[test]
fn a_run_has_at_most_one_thousand_cases() {
    let run = |policies: usize, conditions: usize| {
        let names = |count: usize| (0..count).map(|n| n.to_string());
        let mut run = settings(10, &["base"]);
        run.policies = names(policies).map(Policy::new).collect();
        run.conditions = names(conditions).map(Condition::new).collect();
        assert_eq!(run.cases(), policies * conditions);
        faults(&run)
    };
    assert_eq!((run(200, 5), run(1, 1000)), (vec![], vec![]));
    let many = |field: &str, text: &str| [fault(FaultCode::TooManyCases, field, text)];
    assert_eq!(
        run(77, 13),
        many(
            "conditions",
            "gives 77 policies * 13 conditions = 1001 cases. The limit is 1000."
        )
    );
    assert_eq!(
        run(1, 1001),
        many(
            "conditions",
            "gives 1 policy * 1001 conditions = 1001 cases. The limit is 1000."
        )
    );
    let with_events = |run_times: i64, conditions: usize, setups: i64, policies: usize| {
        let mut run = settings(10, &["1", "2", "3", "4", "5", "6", "7"][..policies]);
        run.conditions = (0..conditions)
            .map(|n| Condition::new(n.to_string()))
            .collect();
        let range = |n: i64| Range::normal(n.into(), n.into());
        run.event_variants.run_time_pct = (0..run_times).map(range).collect();
        run.event_variants.setup_time_pct = (0..setups).map(range).collect();
        faults(&run)
    };
    assert_eq!(with_events(100, 1, 2, 5), []);
    assert_eq!(
        with_events(13, 11, 1, 7),
        many(
            "event_variants",
            "gives 7 policies * 11 conditions * 13 event combinations = 1001 cases. The limit is 1000."
        )
    );
    // Too many policies alone keep their own fault.
    assert_eq!(
        run(1001, 1),
        [fault(
            FaultCode::InvalidSetting,
            "policies",
            "must have from 1 to 1000 entries"
        )]
    );
}

#[test]
fn replans_count_every_condition() {
    let mut run = settings(10, &["daily", "weekly"]);
    run.policies[1].replan_days = 7;
    run.trials = 3;
    assert_eq!(run.replans(), Some(12 * 3));
    run.conditions.push(Condition::new("more"));
    assert_eq!(run.replans(), Some(12 * 3 * 2));
}

// ---- The list of all settings ----

/// A change with this mode and number, as JSON.
fn change(setting: &Setting, mode: Mode, number: Decimal) -> Value {
    let whole = mode == Mode::Set && setting.value_type == ValueType::Whole;
    let value = if whole {
        json!(i64::try_from(number).unwrap())
    } else {
        json!(number.to_string())
    };
    json!({mode.key(): value})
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
                fields[key.replace("_from", "_data_set")] = json!({"id": "a"});
            }
            fields[key] = value;
        }
    }
    fields["generated_orders"] = orders;
    fields["generated_stock"] = stock;
    fields
}

/// The run with one value of a setting. All other rules are kept.
fn run_with(setting: &Setting, value: Value) -> Result<RunSettings, String> {
    let mut policy = json!({"name": "base"});
    let mut condition = json!({"name": "today"});
    match setting.place {
        Place::Policy => policy[setting.key] = value,
        Place::ItemSettings => policy["item_settings"] = json!({setting.key: value}),
        Place::Conditions => condition[setting.key] = value,
        Place::EventVariants => unreachable!("an event has its own list"),
        Place::Run | Place::GeneratedOrders | Place::GeneratedStock => {
            return read(policy, start_with(setting.place, setting.key, value));
        }
    }
    if ["replan_days", "schedule_days"].contains(&setting.key) {
        let days = policy[setting.key].clone();
        policy["replan_days"] = days.clone();
        policy["display_horizon_days"] = days;
    }
    read(
        policy,
        json!({"conditions": [condition], "event_variants": planner_events()}),
    )
}

#[test]
fn the_list_has_every_field_of_the_types_and_no_other_one() {
    let number = Some(ByGroup::All(Change::Percent(Decimal::ONE)));
    let days = Some(ByGroup::All(Change::Set(1)));
    let policy = Policy {
        schedule_days: Some(1),
        release_days: Some(1),
        released_work_dates: Some(ReleasedWorkDates::Schedule),
        allow_short_production: Some(true),
        combine_days: Some(sim_core::settings::CombineDays::Item),
        plan_capacity: Some(true),
        capacity_limit_pct: Some(Decimal::ONE),
        capacity_buffer_days: Some(1),
        combine_start: Some(mrp_core::CombineStart::Fixed),
        open_order_tolerance_days: Some(Some(5)),
        capacity_period_days: Some(1),
        item_settings: ItemSettings {
            safety_stock_qty: number,
            safety_stock_days: days,
            order_period_days: days,
            fixed_order_qty: number,
            reorder_point_qty: number,
            max_stock_qty: number,
            order_early_days: days,
            planned_yield_pct: number,
            scrap_allowance_pct: number,
            planning_method: Some(ByGroup::All(Change::Set(PlanningChoice::Rop))),
            forecast_qty: number,
            // An entry has the same settings, and the list of the settings does not name it.
            items: Vec::new(),
        },
        ..Policy::new("base")
    };
    let condition = Condition {
        supplier_lead_time_days: Some(Change::Set(1)),
        transfer_days: Some(Change::Set(1)),
        setup_time: Some(Change::Percent(Decimal::ONE)),
        sales_qty: Some(Change::Percent(Decimal::ONE)),
        sales_known_days: Some(Change::Set(1)),
        ..Condition::new("today")
    };
    let keys = |value: Value, without: &[&str]| -> BTreeSet<String> {
        let names = value.as_object().unwrap().keys().cloned();
        names.filter(|name| !without.contains(&&**name)).collect()
    };
    let items = serde_json::to_value(&policy.item_settings).unwrap();
    let policy = serde_json::to_value(policy).unwrap();
    let condition = serde_json::to_value(condition).unwrap();
    let orders = GeneratedOrders::new(StartPreset::Steady, 90);
    let orders = serde_json::to_value(orders).unwrap();
    let stock = serde_json::to_value(GeneratedStock::default()).unwrap();
    for (place, fields, count) in [
        (Place::Policy, keys(policy, &["name", "item_settings"]), 19),
        (Place::ItemSettings, keys(items, &[]), 11),
        (Place::Conditions, keys(condition, &["name"]), 5),
        (Place::GeneratedOrders, keys(orders, &[]), 16),
        (Place::GeneratedStock, keys(stock, &[]), 7),
    ] {
        let listed = SETTINGS.iter().filter(|setting| setting.place == place);
        let listed: Vec<_> = listed.map(|setting| setting.key.to_owned()).collect();
        assert_eq!(listed.len(), count, "{place:?}");
        assert_eq!(listed.into_iter().collect::<BTreeSet<_>>(), fields);
    }
    let labels: BTreeSet<_> = SETTINGS.iter().map(|setting| setting.label).collect();
    assert_eq!(labels.len(), SETTINGS.len(), "each label is unique");
}

#[test]
fn the_limits_of_the_list_pass_and_the_next_values_fail() {
    let mut tested = 0;
    for setting in SETTINGS {
        let mut modes = setting.modes.to_vec();
        if setting.modes.is_empty() && setting.min.is_some() {
            modes.push(Mode::Set);
        }
        for mode in modes {
            let (min, max, places) = match mode {
                Mode::Set => (setting.min, setting.max, setting.decimal_places),
                Mode::Percent => (setting.percent_min, setting.percent_max, Some(4)),
            };
            let step = Decimal::new(1, places.unwrap_or(6));
            let valid = |value: Decimal| {
                let mut json = change(setting, mode, value);
                if setting.modes.is_empty() {
                    json = json[mode.key()].take();
                }
                let run = run_with(setting, json);
                run.is_ok_and(|run| {
                    let found = faults(&run);
                    // A long horizon can also pass the last date, which depends on the start.
                    found
                        .iter()
                        .all(|(_, _, text)| text.starts_with("goes past"))
                })
            };
            let place = format!("{} {}", setting.key, mode.key());
            for (limit, next) in [(min, -step), (max, step)] {
                if let Some(limit) = limit {
                    assert!(valid(limit), "{place} {limit}");
                    // The JSON reader has the highest value of these three, not the type.
                    let reader = ["replan_days", "schedule_days", "display_horizon_days"]
                        .contains(&setting.key);
                    if reader && next > Decimal::ZERO {
                        continue;
                    }
                    assert!(!valid(limit + next), "{place} {limit} {next}");
                    tested += 1;
                }
            }
            // One is a value of every setting except those with a higher limit.
            let one = min.unwrap_or(Decimal::ONE).max(Decimal::ONE);
            assert_eq!(setting.number_fault(mode, one), None, "{place}");
        }
        for mode in [Mode::Set, Mode::Percent] {
            if !setting.modes.is_empty() && !setting.modes.contains(&mode) {
                assert!(setting.mode_fault(mode).is_some());
            }
        }
    }
    assert!(tested > 40, "{tested} limits");
}

#[test]
fn choices_groups_and_events_of_the_list_match_the_rules() {
    for setting in SETTINGS {
        let choices = setting.choices.unwrap_or_default();
        for choice in choices {
            let value = serde_json::to_value(choice.value).unwrap();
            let value = if setting.modes.is_empty() {
                value
            } else {
                json!({"set": value})
            };
            let run = run_with(setting, value).unwrap();
            assert_eq!(faults(&run), [], "{} {choice:?}", setting.key);
        }
        if setting.value_type == ValueType::Choice {
            assert!(!choices.is_empty(), "{}", setting.key);
        }
        if setting.place == Place::ItemSettings {
            let one = match setting.choices {
                Some(choices) => json!({"set": choices[0].value}),
                None => change(setting, setting.modes[0], Decimal::ONE),
            };
            for group in ItemGroup::ALL {
                let run = run_with(setting, json!({group.key(): one})).unwrap();
                let known = setting.groups.contains(&group);
                assert_eq!(faults(&run).is_empty(), known, "{} {group:?}", setting.key);
            }
            // Without the events, exactly the settings with an event have a fault.
            let mut run = run_with(setting, one).unwrap();
            run.event_variants = EventVariants::default();
            let codes: Vec<_> = faults(&run).into_iter().map(|(code, _, _)| code).collect();
            let expected: &[_] = match setting.needs_event {
                Some(_) => &[FaultCode::MissingEvent],
                None => &[],
            };
            assert_eq!(codes, expected, "{}", setting.key);
        } else {
            assert!(setting.groups.is_empty() && setting.needs_event.is_none());
        }
    }
}

#[test]
fn the_list_has_the_form_of_the_contract() {
    let shown = |place, key| serde_json::to_value(setting(place, key).unwrap()).unwrap();
    assert_eq!(
        shown(Place::ItemSettings, "planned_yield_pct"),
        json!({
            "key": "planned_yield_pct", "place": "item_settings", "label": "Planned yield",
            "help": "Good units that the plan expects from 100 started units.",
            "unit": "percent", "type": "decimal", "modes": ["set", "percent"],
            "min": "0.0001", "max": "100", "decimal_places": 4,
            "percent_min": "-99.9999", "percent_max": "1000",
            "choices": null, "groups": ["purchased", "assembly", "finished"],
            "needs_event": "assembly_scrap_pct", "vary": true
        })
    );
    assert_eq!(
        shown(Place::Policy, "allow_short_production"),
        json!({
            "key": "allow_short_production", "place": "policy", "label": "Short production",
            "help": "If units are lost, each released order that waits for them runs with fewer units, and MRP plans the missing units as new orders. No means that the order waits until the units are made again.",
            "unit": null, "type": "flag", "modes": [], "min": null, "max": null,
            "decimal_places": null, "percent_min": null, "percent_max": null,
            "choices": [{"value": true, "label": "Yes"}, {"value": false, "label": "No"}],
            "groups": [], "needs_event": null, "vary": true
        })
    );
    let short = setting(Place::Policy, "allow_short_production").unwrap();
    assert_eq!(short.default, DefaultValue::Flag(true));
    let early = shown(Place::Policy, "max_days_early");
    assert_eq!(
        (&early["min"], &early["max"]),
        (&json!("-1"), &json!("2147483647"))
    );
    assert_eq!(early["percent_min"], Value::Null);
    let capacity = shown(Place::Policy, "plan_capacity");
    assert_eq!(
        capacity["choices"][0],
        json!({"value": true, "label": "Yes"})
    );
    assert_eq!(setting(Place::Conditions, "events"), None);
    assert_eq!(setting(Place::Policy, "safety_stock_qty"), None);
}

/// Every event with one variant whose numbers are inside the limits.
fn one_variant_each() -> EventVariants {
    let range = Range::normal(Decimal::ONE, Decimal::TWO);
    let late = LateVariant {
        percent: Decimal::ONE,
        days: range,
    };
    EventVariants {
        setup_time_pct: vec![range],
        run_time_pct: vec![range],
        part_use_pct: vec![range],
        assembly_scrap_pct: vec![range],
        late_purchases: vec![late],
        late_transfers: vec![late],
        station_stops: vec![StopVariant {
            mean_open_hours: Decimal::ONE,
            repair_hours: range,
        }],
        vendor_performance: vec![true],
        vendor_outages: vec![OutageVariant {
            mean_days_between: Decimal::ONE,
            days: range,
        }],
    }
}

#[test]
fn the_list_has_every_value_of_every_event_with_its_limits() {
    let complete = serde_json::to_value(one_variant_each()).unwrap();
    let listed: Vec<_> = EVENTS.iter().map(|event| event.key).collect();
    assert_eq!(listed, EventKey::ALL);
    let keys: BTreeSet<_> = complete.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        EVENTS.iter().map(|e| e.key.key().to_owned()).collect()
    );
    let mut tested = 0;
    for event in EVENTS {
        let key = event.key.key();
        assert_eq!(serde_json::to_value(event.key).unwrap(), json!(key));
        let variant = &complete[key][0];
        if *variant == json!(true) {
            assert!(event.values.is_empty(), "{key} is only on or off");
            for wrong in [json!([false]), json!([true, true])] {
                let run = read(
                    json!({"name": "base"}),
                    json!({"event_variants": {key: wrong}}),
                );
                let found = faults(&run.unwrap());
                assert_eq!(found[0].1, format!("event_variants.{key}"));
            }
            continue;
        }
        // Every number of the JSON is in the list.
        let numbers = |value: &Value| {
            let fields = value.as_object().unwrap().values();
            fields
                .filter(|v| {
                    v.as_str()
                        .is_some_and(|text| text.parse::<Decimal>().is_ok())
                })
                .count()
        };
        let nested = variant.as_object().unwrap().values();
        let nested: usize = nested.filter(|v| v.is_object()).map(numbers).sum();
        assert_eq!(event.values.len(), numbers(variant) + nested, "{key}");
        for value in event.values {
            let found = |number: Decimal| {
                let mut document = json!({key: [variant]});
                let pointer = format!("/{key}/0/{}", value.path.replace('.', "/"));
                *document.pointer_mut(&pointer).unwrap() = json!(number.to_string());
                // The other end of the range can be on the wrong side.
                let other = match value.path {
                    path if path.ends_with("low") => Some(("low", "high", value.max)),
                    path if path.ends_with("high") => Some(("high", "low", value.min)),
                    _ => None,
                };
                if let Some((from, to, limit)) = other {
                    let pointer = pointer.replace(from, to);
                    *document.pointer_mut(&pointer).unwrap() = json!(limit.to_string());
                }
                let run = read(json!({"name": "base"}), json!({"event_variants": document}));
                let found = faults(&run.unwrap());
                found
                    .into_iter()
                    .map(|(_, field, _)| field)
                    .collect::<Vec<_>>()
            };
            let step = Decimal::new(1, value.decimal_places);
            assert_eq!(
                found(value.min),
                Vec::<String>::new(),
                "{key} {}",
                value.path
            );
            assert_eq!(
                found(value.max),
                Vec::<String>::new(),
                "{key} {}",
                value.path
            );
            let field = format!("event_variants.{key}[0].{}", value.path);
            assert!(found(value.min - step).contains(&field), "{field}");
            assert!(found(value.max + step).contains(&field), "{field}");
            assert_eq!(found(value.max - step / Decimal::TEN), [field]);
            tested += 1;
        }
    }
    assert_eq!(tested, 20);
}

#[test]
fn every_distribution_has_a_label_and_the_first_one_is_the_default() {
    let types = registry::DISTRIBUTIONS;
    assert_eq!(types[0].value, Distribution::default());
    let names: Vec<_> = types.iter().map(|row| json!(row.value)).collect();
    assert_eq!(json!(names), json!(["normal", "even", "long_tail"]));
    assert_eq!(
        registry::distribution(Distribution::LongTail).label,
        "Long tail"
    );
    let shown = serde_json::to_value(registry::event(EventKey::LatePurchases)).unwrap();
    assert_eq!(shown["key"], "late_purchases");
    assert_eq!(shown["place"], "event_variants");
    assert_eq!(
        shown["values"][1],
        json!({"path": "days.low", "label": "Days late from", "unit": "days",
               "min": "0", "max": "100000", "decimal_places": 6})
    );
}

#[test]
fn a_percent_of_days_rounds_half_up_and_stays_above_zero() {
    let percent = |text: &str, days: u32| Change::<u32>::Percent(number(text)).days(days);
    assert_eq!(Change::Set(7).days(30), 7);
    assert_eq!((percent("0", 13), percent("20", 10)), (13, 12));
    // 5 days plus 10 percent are 5.5 days.
    assert_eq!((percent("10", 5), percent("-10", 5)), (6, 5));
    assert_eq!((percent("-100", 5), percent("1000", 0)), (0, 0));
}

#[test]
fn only_changes_of_the_data_need_other_inputs() {
    let plain = Condition::new("a");
    assert!(!plain.changes_data() && plain.has_same_data(&Condition::new("b")));
    let known = Condition {
        sales_known_days: Some(Change::Set(3)),
        ..Condition::new("a")
    };
    assert!(!known.changes_data());
    assert_eq!((known.known_days(), plain.known_days()), (Some(3), None));
    let changes = [
        json!({"supplier_lead_time_days": {"set": 1}}),
        json!({"transfer_days": {"set": 1}}),
        json!({"setup_time": {"percent": "1"}}),
        json!({"sales_qty": {"percent": "1"}}),
    ];
    for change in changes {
        let mut entry = change.clone();
        entry["name"] = json!("b");
        let condition: Condition = serde_json::from_value(entry).unwrap();
        assert!(condition.changes_data(), "{change}");
        assert!(!condition.has_same_data(&plain), "{change}");
    }
}
