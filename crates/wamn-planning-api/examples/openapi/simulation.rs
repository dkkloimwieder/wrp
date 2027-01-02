//! Requests of the factory simulation.

use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use sim_core::registry::{
    self, DISTRIBUTIONS, EVENTS, Mode, Place, SETTINGS, Setting, ValueType as SettingType,
};
use sim_core::result::{TRIAL_VALUES, Unit, ValueInfo, ValueType, WORK_CENTER_VALUES};
use sim_core::settings::{DEFAULT_PRIORITY_RULE, FaultCode, MAX_EXTRA_HOURS, StartPreset};
use wamn_sim::{DataProblemCode, MAX_DELETED_RUNS};

use super::calls::{JSON, error, error_schema, operation, response, table_read, write};
use super::{TableColumns, array, complete, nullable, object, reference, tables};

const STATUSES: [&str; 4] = ["running", "completed", "failed", "canceled"];

fn or_null(schema: Value) -> Value {
    json!({"oneOf":[schema,{"type":"null"}]})
}

fn with_note(mut schema: Value, text: &str) -> Value {
    schema["description"] = json!(text);
    schema
}

fn whole(minimum: i64, maximum: i64, text: &str) -> Value {
    nullable(json!({"type":"integer","minimum":minimum,"maximum":maximum,"description":text}))
}

fn decimal(text: &str) -> Value {
    json!({"type":"string","description":format!("{text} Decimal string with at most six decimal places.")})
}

fn event_variants() -> Value {
    let types = DISTRIBUTIONS.iter().map(|row| json!(row.value));
    let types: Vec<_> = types.collect();
    let meanings = DISTRIBUTIONS.iter().map(|row| {
        let name = json!(row.value);
        format!("{}: {}", name.as_str().unwrap_or_default(), row.help)
    });
    let meanings: Vec<_> = meanings.collect();
    let distribution = nullable(json!({
        "type":"string","enum":types,
        "description":format!("Which values of the range are common. Default normal. It has no effect on a fixed value, on the choice of the late orders and on the time between two stops. {}", meanings.join(" "))
    }));
    let mut events = json!({});
    for event in EVENTS {
        if event.values.is_empty() {
            let mut list = nullable(array(json!({"type":"boolean","enum":[true]})));
            list["maxItems"] = json!(1);
            list["description"] = json!(format!("{} {}", event.help, event.note));
            events[event.key.key()] = list;
            continue;
        }
        let mut variant = json!({});
        for value in event.values {
            let number = json!({
                "type":"string",
                "description":format!(
                    "{}. Decimal string from {} to {} with at most {} decimal places.",
                    value.label, value.min, value.max, value.decimal_places
                )
            });
            // A path has at most two parts.
            match value.path.split_once('.') {
                None => variant[value.path] = number,
                Some((range, end)) => variant[range][end] = number,
            }
        }
        for field in variant.as_object_mut().into_iter().flatten() {
            let (_, value) = field;
            if value.get("type").is_none() {
                *value = complete(value.take());
            }
        }
        let required = variant.as_object().into_iter().flatten();
        let required: Vec<_> = required.map(|(name, _)| name.clone()).collect();
        let required: Vec<_> = required.iter().map(String::as_str).collect();
        variant["distribution"] = distribution.clone();
        let mut list = nullable(array(object(variant, &required)));
        list["description"] = json!(format!(
            "{} {} low is at most high. Two equal values are a fixed value.",
            event.help, event.note
        ));
        events[event.key.key()] = list;
    }
    let mut events = nullable(object(events, &[]));
    events["description"] = json!(
        "Random events. Each event has a list of variants. An event that is omitted, null or an empty list never happens. One variant counts in every case. With several variants, each combination of the variants of all events is one condition, and each policy runs in each condition. Policies multiplied by conditions is at most 1,000."
    );
    events
}

/// A change object with the modes of a setting.
fn change(setting: &Setting) -> Value {
    let mut fields = json!({});
    for mode in setting.modes {
        fields[mode.key()] = match (mode, setting.value_type) {
            (Mode::Set, SettingType::Whole) => json!({"type":"integer"}),
            (Mode::Set, SettingType::Choice) => {
                let choices = setting.choices.unwrap_or_default().iter();
                let choices: Vec<_> = choices.map(|choice| json!(choice.value)).collect();
                json!({"type":"string","enum":choices})
            }
            _ => json!({"type":"string","description":"Decimal string."}),
        };
        if let (Mode::Set, Some(min)) = (mode, setting.min) {
            let max = setting.max.map(|max| format!(" and at most {max}"));
            let max = max.unwrap_or_default();
            fields["set"]["description"] = json!(format!("At least {min}{max}."));
        }
    }
    fields
}

/// The changes of a place, one property for each setting.
fn changes(place: Place) -> Value {
    let mut properties = json!({});
    for setting in SETTINGS.iter().filter(|setting| setting.place == place) {
        let mut fields = change(setting);
        let one = object(fields.clone(), &[]);
        for group in setting.groups {
            fields[group.key()] = one.clone();
        }
        let mut schema = nullable(object(fields, &[]));
        let groups = if setting.groups.is_empty() {
            ""
        } else {
            " Either one change for all items or one change for each group."
        };
        let modes = match setting.modes {
            [Mode::Set] => "",
            [Mode::Percent] => " percent is a change of the stored value.",
            _ => {
                " A change has exactly one of set and percent. percent is a change of the stored value."
            }
        };
        let event = setting.needs_event.map(|event| {
            let label = registry::event(event).label;
            format!(" It needs at least one variant of the event {label}.")
        });
        schema["description"] = json!(format!(
            "{}. {}{modes}{groups}{}",
            setting.label,
            setting.help,
            event.unwrap_or_default()
        ));
        properties[setting.key] = schema;
    }
    properties
}

fn condition() -> Value {
    let mut condition = changes(Place::Conditions);
    condition["name"] = json!({"type":"string","minLength":1,"maxLength":200,"description":"Different for each condition."});
    condition
}

/// The changes of one item at one site.
fn item_entry() -> Value {
    let mut fields = json!({
        "item":{"type":"string","description":"Number of the item."},
        "site":{"type":"string","description":"Number of the site."}
    });
    for setting in SETTINGS
        .iter()
        .filter(|row| row.place == Place::ItemSettings)
    {
        fields[setting.key] = nullable(object(change(setting), &[]));
        fields[setting.key]["description"] = json!(format!("{}. {}", setting.label, setting.help));
    }
    object(fields, &["item", "site"])
}

fn item_settings() -> Value {
    let mut fields = changes(Place::ItemSettings);
    let mut items = nullable(array(reference("SimulationItemChange")));
    items["description"] = json!(
        "Own changes of single items. An entry wins over the group of its item, for each setting alone. Its order_period_days also wins over combine_days of the policy. An unknown item and a setting without an effect on the item are an error of the case."
    );
    fields["items"] = items;
    fields
}

/// The settings of a policy by their path, as the changes of a policy have them.
fn policy_paths(stored: bool) -> Value {
    let mut paths = policy(stored);
    if let Some(fields) = paths.as_object_mut() {
        fields.remove("item_settings");
        if let Value::Object(items) = item_settings() {
            let items = items.into_iter();
            fields.extend(items.map(|(key, value)| (format!("item_settings.{key}"), value)));
        }
    }
    paths
}

fn extra_hours() -> Value {
    let entry = complete(json!({
        "work_center":{"type":"string","description":"Number of the work center."},
        "site":{"type":"string","description":"Number of its site."},
        "hours":{"type":"string","description":"Decimal string from 0 to 24 with at most 2 decimal places. Each station works these hours longer after its last shift of each day with a shift. The extra time ends at the start of the next shift at the latest."}
    }));
    let mut list = nullable(array(entry));
    list["maxItems"] = json!(MAX_EXTRA_HOURS);
    list["description"] = json!(
        "Work centers with longer days in the factory, in the plans and in the open hours of the results. The stored shifts never change. A job costs only its working hours, so the results have no price of the extra hours. Omitted without an entry."
    );
    list
}

fn policy(stored: bool) -> Value {
    let mut rules = vec!["due_date", "critical_ratio", "latest_start"];
    if stored {
        rules.insert(1, "priority_due_date");
    }
    let system = "Omit or send null for the system setting.";
    json!({
        "replan_days":whole(1, i32::MAX.into(), "Calendar days from one MRP run to the next. Default 1."),
        "schedule_days":whole(1, i32::MAX.into(), "Calendar days from one schedule to the next, at most replan_days. Each MRP run also makes a new schedule. Default 1."),
        "release_days":whole(0, i32::MAX.into(), "Calendar days of the release window. A planned work order with a scheduled start in the window becomes a real job. 0 means at its start. Otherwise at least replan_days. Default 7, or replan_days if it is more."),
        "released_work_dates":nullable(json!({"type":"string","enum":["planned","schedule"],"description":"MRP uses the dates and hours at release (planned) or from the last schedule (schedule, the default). With schedule, the published start stays visible. The finish is no earlier than today. MRP books overdue open hours today and counts only the remaining part of a running slot."})),
        "allow_short_production":{"type":["boolean","null"],"description":"Whether each released work order or transfer that waits for lost units runs with fewer units. MRP then plans the missing units as new orders. false means that the order keeps its quantity and waits until the units are made again. true also lets a job start with the units that its parts allow, if its real use of parts is above the plan. An order that waits for a late purchase, transfer or job always keeps its quantity. Default true."},
        "display_horizon_days":whole(1, i32::MAX.into(), "Calendar days that each plan covers. At least replan_days. Default 180."),
        "combine_start":nullable(json!({"type":"string","enum":["fixed","first_need"]})),
        "open_order_tolerance_days":whole(0, i32::MAX.into(), "Count open orders up to this many days late. Zero means on time. Null counts every order from the first day. Omit to use the system setting."),
        "capacity_period_days":nullable(json!({"type":"integer","enum":[1,7]})),
        "combine_days":{"type":["integer","string","null"],"minimum":0,"maximum":i32::MAX,"pattern":"^item$","description":format!("Calendar days of needs to combine into one lot, or \"item\" for the policy of each item. {system}")},
        "plan_capacity":{"type":["boolean","null"],"description":format!("Whether MRP plans with capacity. {system}")},
        "capacity_limit_pct":nullable(json!({"type":"string","description":format!("Decimal string from 1 to 100. A limit on the work center wins. {system}")})),
        "capacity_buffer_days":whole(0, i32::MAX.into(), &format!("Preferred buffer in site working days. {system}")),
        "max_days_early":whole(-1, i32::MAX.into(), "Calendar days that an order may start before the MRP release date. -1 removes the limit. Default 0."),
        "material_scope":nullable(json!({"type":"string","enum":["operation","order"],"description":"Default operation."})),
        "supply_links":json!({"type":"string","enum":["shared","fixed"],"default":"shared"}),
        "priority_policy":nullable(json!({"type":"string","enum":rules,"description":format!("Which work gets its place first. latest_start: due date minus the remaining work, counted in the normal opening hours. Default {}.", DEFAULT_PRIORITY_RULE.name())})),
        "forecast_scenario":nullable(json!({"type":"string","description":"Default baseline. Every other scenario needs at least one forecast row."})),
        "item_settings":with_note(nullable(object(item_settings(), &[])), "Changes of the stored item settings that only the planner of this policy sees."),
        "vendor_choice":nullable(json!({"type":"string","enum":["stored","cheapest","fastest","most_reliable"],"description":"Which purchase source of an item and site MRP prefers. stored: the lowest priority. cheapest: the lowest price. fastest: the shortest lead time. most_reliable: the fewest days late on average. A source without a value comes last. The estimated cost keeps the stored priority. Default stored."})),
        "extra_hours":extra_hours()
    })
}

/// The settings of a place of the start, one property for each setting.
fn start_fields(place: Place) -> Value {
    let mut properties = json!({});
    for setting in SETTINGS.iter().filter(|setting| setting.place == place) {
        let mut schema = match setting.value_type {
            SettingType::Whole => json!({"type":"integer"}),
            SettingType::Flag => json!({"type":"boolean"}),
            SettingType::Choice => {
                let choices = setting.choices.unwrap_or_default().iter();
                let choices: Vec<_> = choices.map(|choice| json!(choice.value)).collect();
                json!({"type":"string","enum":choices})
            }
            _ => json!({"type":"string"}),
        };
        for (name, limit) in [("minimum", setting.min), ("maximum", setting.max)] {
            if let Some(limit) = limit.and_then(|limit| limit.to_i64()) {
                schema[name] = json!(limit);
            }
        }
        schema["description"] = json!(format!("{}. {}", setting.label, setting.help));
        properties[setting.key] = nullable(schema);
    }
    properties
}

/// The complete object of a generator, or null.
fn generator(place: Place, text: &str) -> Value {
    let mut schema = nullable(object(start_fields(place), &[]));
    schema["description"] = json!(text);
    schema
}

const GENERATED_ORDERS: &str = "Values of the generated orders. Possible only with orders_from generated. Each omitted field has the value of start_preset. The orders have either a load (load_percent) or the smallest and the largest quantity of a line (min_qty and max_qty).";
const GENERATED_STOCK: &str = "Values of the generated opening stock. Possible only with stock_from generated. Each omitted field has the value of start_preset.";

fn settings(stored: bool) -> Value {
    let mut named = policy(stored);
    named["name"] = json!({"type":"string","minLength":1,"maxLength":200,"description":"Different for each policy."});
    let mut policies = array(object(named, &["name"]));
    policies["minItems"] = json!(1);
    policies["maxItems"] = json!(sim_core::settings::MAX_POLICIES);
    policies["description"] =
        json!("The policies to compare. The first one is the base of the comparison.");
    let mut conditions = nullable(array(object(condition(), &["name"])));
    conditions["description"] = json!(
        "The world outside of the policies. Each policy runs in each condition. Omitted, null or an empty list means one condition with the stored data. The planner knows every change except the sales that are not known yet. The estimated cost and all stock values use the stored data in each condition."
    );
    let mut vary = nullable(array(object(
        json!({
            "place":{"type":"string","enum":["policy","item_settings","conditions"]},
            "setting":{"type":"string","description":"The key of a setting of this place."},
            "group":nullable(json!({"type":"string","enum":["purchased","assembly","finished"],"description":"Only for item_settings."})),
            "values":{"type":"array","minItems":1,"maxItems":999,"items":{"type":["integer","boolean","string","object","null"],"additionalProperties":true},"description":"Values in the form of the setting. Null means the stored value, but not for a policy setting."}
        }),
        &["place", "setting", "values"],
    )));
    vary["description"] = json!(
        "Settings to compare with several values, at most 20 entries. Each value gives one more policy or condition, a copy of the first one with this value and a name such as Early start: 14. An entry that is equal to an earlier one is left out."
    );
    let mut settings = object(
        json!({
            "note":nullable(json!({"type":"string","maxLength":500,"description":"Free text for the list."})),
            "start_date":{"type":"string","format":"date","description":"First simulated date in the planning time zone."},
            "warm_up_days":whole(0, 3649, "Simulated days before the results count. Together with days at most 3650. If it is omitted, the start reads the item data and uses the longest chain of lead times of the items with an open sale, but at least 120 days. Fewer days give a warning."),
            "days":whole(1, 3650, "Counted days after the warm-up. Default 90."),
            "max_extra_days":whole(0, 366, "Most calendar days after the counted days in which a trial waits for its open lines. The factory works on with the same plans, events and later sales. A trial ends as soon as each due line is shipped. 0 ends each trial with the last counted day. One value for all policies. Default 180."),
            "holding_cost_pct":nullable(json!({"type":"string","description":"Holding cost of one year in percent of the stock value, a decimal string from 0 to 1000. It changes no decision. The default is the system setting."})),
            "trials":whole(1, 1000, "Repetitions of each policy with other random events. Default 1."),
            "seed":whole(0, (1 << 53) - 1, "Start value of the random events. Default 0."),
            "threads":nullable(json!({"type":"integer","minimum":1,"description":"Threads of the calculation. At most and by default the number of processors of the service. The results do not depend on it."})),
            "policies":policies,
            "conditions":conditions,
            "event_variants":event_variants(),
            "vary":vary,
            "vary_combinations":nullable(json!({"type":"boolean","description":"Pair all values of two settings on the same policy or condition. Default false changes one setting at a time. Every policy runs in every condition. The limit is 1,000 cases including event combinations. The 200,000 item entry limit also includes the new policies."}))
        }),
        &["start_date", "policies"],
    );
    let fields = &mut settings["properties"];
    if let (Some(fields), Value::Object(start)) = (fields.as_object_mut(), start_fields(Place::Run))
    {
        fields.extend(start);
    }
    fields["generated_orders"] = generator(Place::GeneratedOrders, GENERATED_ORDERS);
    fields["generated_stock"] = generator(Place::GeneratedStock, GENERATED_STOCK);
    for name in ["orders_data_set", "stock_data_set"] {
        let choice = name.replace("data_set", "from");
        fields[name] = with_note(
            nullable(object(
                json!({"id":{"type":"string","format":"uuid"}}),
                &["id"],
            )),
            &format!(
                "A data set. Required with {choice} data_set, and not possible with another value."
            ),
        );
    }
    settings["description"] = json!(
        "Null has the same meaning as an omitted field. Unknown fields are errors. The detail of a run returns the settings with a value for every default."
    );
    settings
}

/// The settings in the detail of a run. A start does not accept the fields that it adds.
fn stored_settings() -> Value {
    let mut settings = settings(true);
    let number = json!({"type":"string","description":"Decimal string."});
    let range = complete(json!({"low":number,"likely":number,"high":number}));
    let late = nullable(complete(json!({"percent":number,"days":range})));
    let stops = nullable(complete(
        json!({"mean_open_hours":number,"repair_hours":range}),
    ));
    let range = nullable(range);
    let mut events = nullable(object(
        json!({
            "station_stops":stops,"setup_time_factor":range,"run_time_factor":range,
            "late_purchases":late,"late_transfers":late,"variable_consumption_pct":range,
            "random_scrap_pct":range
        }),
        &[],
    ));
    events["description"] = json!(
        "Only in a run from before the variants. The old form of the random events with low, likely and high. A new start refuses it, so ask for new event_variants."
    );
    settings["properties"]["events"] = events;
    settings["description"] = json!(
        "The settings with a value for every default. Without events, a new start accepts them. The conditions are the entries before the matrix with the event variants."
    );
    settings
}

// What a value means. The name, the type and the unit come from the result itself.
fn meaning(name: &str) -> &'static str {
    match name {
        "lines_due" => "Sales lines with a need date in the counted days.",
        "lines_on_time" => "Lines with the full quantity shipped by the end of the need date.",
        "lines_late" => "Lines shipped after the need date.",
        "lines_not_shipped" => {
            "Lines that are still open after the last extra day of the trial. Without extra days, lines that are open after the last counted day."
        }
        "missed_lines" => "lines_due minus lines_on_time. The comparison uses this value.",
        "average_days_late" => "Average of the lines shipped late. Null without such a line.",
        "max_days_late" => "Highest value of the lines shipped late. Null without such a line.",
        "average_age_not_shipped" => {
            "Average days past the need date of the lines not shipped, until the last extra day of the trial. Null without such a line."
        }
        "average_days_late_all" => {
            "Average of the lines shipped late and the lines not shipped. A line not shipped has the days from its need date to the last extra day. Null without such a line. The comparison uses this value and counts a trial with all lines on time as 0 days."
        }
        "purchased_value_avg" => "Average stock of purchased items.",
        "purchased_value_max" => "Highest stock of purchased items.",
        "assembly_value_avg" => "Average stock of assemblies that other items use.",
        "assembly_value_max" => "Highest stock of assemblies that other items use.",
        "finished_value_avg" => "Average stock of finished items.",
        "finished_value_max" => "Highest stock of finished items.",
        "stock_value_avg" => "Average of the complete stock. The comparison uses this value.",
        "stock_value_max" => {
            "Highest value of the complete stock. This is not the sum of the three highest values."
        }
        "wip_value_avg" => "Average work in progress.",
        "wip_value_max" => "Highest work in progress.",
        "transit_value_avg" => "Average goods in transit.",
        "transit_value_max" => "Highest goods in transit.",
        "processing_value_avg" => "Average received goods that are not usable yet.",
        "processing_value_max" => "Highest received goods that are not usable yet.",
        "setup_hours" => "Hours of setup.",
        "run_hours" => "Hours of production.",
        "stop_hours" => "Hours of station stops. They are not part of the load.",
        "stop_open_hours" => {
            "The part of the stop hours in the open hours of the stations. For a work center, setup, run and these hours together are never above the open hours. Null for a run from before this value."
        }
        "open_hours" => "Open hours of the stations.",
        "load_pct" => "Setup and run hours in percent of the open hours. Null without open hours.",
        "output_standard_cost" => {
            "Good units of the completed jobs at the estimated cost of the preferred source."
        }
        "job_cost_at_standard" => {
            "Cost of the completed jobs with parts at estimated cost. Minus output_standard_cost this is the sum of the five differences cause_lot_size to cause_source."
        }
        "cause_lot_size" => "Difference from lots of another size than the normal lot size.",
        "cause_run_time" => "Difference from run hours above or below the rate.",
        "cause_material" => "Difference from the quantity of parts used.",
        "cause_scrap" => {
            "Difference from good units above or below the planned yield, without the work and the parts that the lost units did not need any more."
        }
        "cause_source" => "Difference from a make source that is not the preferred one.",
        "cause_source_received" => {
            "Difference from the source of bought and transferred units. It is not part of the five."
        }
        "loss_value" => {
            "Run cost of the jobs without good units. It is already part of job_cost_at_standard."
        }
        "scrapped_value" => {
            "Parts at estimated cost and work of the lost units until their loss, also of open jobs. It is only information: the good units carry this cost, or loss_value has it. Do not add it to another value. Null for a run from before this value."
        }
        "reduced_orders" => {
            "Work orders and transfers whose order quantity fell for the first time in the counted days. The reason is scrap, a lost unit of a part or a use of parts above the plan. Each order counts once. Null for a run from before this value."
        }
        _ => unreachable!("Missing description of {name}"),
    }
}

fn unit(unit: Unit) -> &'static str {
    match unit {
        Unit::Lines => "sales lines",
        Unit::Days => "days",
        Unit::Money => "money in the one currency of the catalog",
        Unit::Hours => "hours",
        Unit::Percent => "percent",
        Unit::Orders => "orders",
    }
}

fn statistics<T>(infos: &[ValueInfo<T>]) -> Value {
    let mut fields = json!({});
    for info in infos {
        let number = match info.value_type {
            ValueType::Integer => "A whole number in each trial",
            ValueType::Decimal => "A decimal number",
        };
        fields[info.name] = with_note(
            reference("SimulationStatistic"),
            &format!("{} {number}, in {}.", meaning(info.name), unit(info.unit)),
        );
    }
    fields
}

fn schemas(schemas: &mut Value) {
    schemas["SimulationItemChange"] = item_entry();
    schemas["SimulationCenterChange"] = complete(json!({
        "work_center":{"type":"string","description":"Number of the work center."},
        "site":{"type":"string","description":"Number of its site."},
        "extra_hours":{"type":"string","description":"The hours of extra_hours in a policy. The result of the test has no price of these hours."}
    }));
    let number = |text: &str| nullable(json!({"type":"string","description":text}));
    schemas["SimulationStatistic"] = json!({
        "description":"One value over all trials. With one trial it has only value. Numbers are decimal strings. A trial without the value does not count. If no trial has it, the numbers are null.",
        "oneOf":[
            complete(json!({"value":number("The value of the only trial.")})),
            complete(json!({
                "mean":number("Mean, rounded to six decimal places."),
                "p10":number("Value at 10 percent. Of n sorted values, the number ceil(0.1 * n)."),
                "p50":number("Value at 50 percent."),
                "p90":number("Value at 90 percent."),
                "trials_with_value":{"type":"integer","minimum":0}
            }))
        ]
    });
    let count = json!({"type":"integer","minimum":0});
    schemas["SimulationOutcomes"] = with_note(
        complete(json!({
            "better":count,"equal":count,"worse":count,
            "mean":decimal("Mean of the differences."),
            "p10":decimal("Difference at 10 percent."),
            "p90":decimal("Difference at 90 percent.")
        })),
        "Each trial is compared with the same trial of the first policy. better, equal and worse are numbers of trials. A difference is the value of this policy minus the value of the first policy. More lines on time are better. For all other values, less is better.",
    );
    schemas["SimulationSettings"] = settings(false);
    schemas["SimulationStoredSettings"] = stored_settings();
    let field = |text: &str| json!({"type":"string","description":text});
    let codes: Vec<_> = FaultCode::ALL
        .iter()
        .map(|code| json!(code))
        .chain(DataProblemCode::before_start().map(|code| json!(code)))
        .collect();
    schemas["SimulationError"] = object(
        json!({
            "code":{"type":"string","enum":codes,"description":"The first six codes name a wrong setting: invalid_setting for a wrong type, value or name, unsupported_mode, conflicting_settings, missing_event, too_many_cases and too_many_values. too_many_values means that the daily values of items and work centers exceed the memory limit. Chart limits count at most the number of threads plus three cases. Every other code names data that a simulation cannot start with."},
            "field":field("Only for a wrong setting. Place of the value, for example policies[1].capacity_limit_pct or event_variants.late_purchases[0].days.high."),
            "message":field("For a wrong setting, the text continues a sentence that starts with the field."),
            "count":{"type":"integer","minimum":1,"description":"Number of rows with this data. Absent for a wrong setting."}
        }),
        &["code", "message"],
    );
    let mut hours = json!({"work_center_id":{"type":"string","format":"uuid"}});
    for info in WORK_CENTER_VALUES {
        hours[info.name] = json!({"type":"string","description":meaning(info.name)});
    }
    hours["load_pct"] = nullable(hours["load_pct"].take());
    schemas["SimulationWorkCenterHours"] = complete(hours);
}

fn preset_name() -> Value {
    let presets = StartPreset::ALL.map(StartPreset::name);
    nullable(
        json!({"type":"string","enum":presets,"description":"Preset of the generated orders. Null without them."}),
    )
}

// The list and the detail share these fields.
fn summary() -> Value {
    let time = |text: &str| json!({"type":"string","format":"date-time","description":text});
    let count = |text: &str| json!({"type":"integer","minimum":0,"description":text});
    let date = |text: &str| json!({"type":["string","null"],"format":"date","description":text});
    let setting = json!({"type":["integer","null"]});
    json!({
        "id":{"type":"string","format":"uuid"},
        "status":{"type":"string","enum":STATUSES,"description":"A canceled or failed run has no results."},
        "note":{"type":["string","null"]},
        "started_at":time("Start of the run."),
        "heartbeat_at":time("Last sign of life, about every two seconds. It stands still while the results are written. If it is much older, the service of the run stopped."),
        "cancel_requested_at":nullable(time("First request to cancel the run, or null. A running run with this time still stops and can only end as canceled.")),
        "completed_at":nullable(time("End of the run. Null while it runs.")),
        "error_message":{"type":["string","null"],"description":"Present for a failed run. One line of text. For problems of the data setup it names at most ten records for each type of problem and gives the number of the others. Some problems appear only after the first ones are corrected. An error of MRP or of the scheduler while the run reads its data setup appears alone. A failure of a trial names the policy, the trial and the date of the plan. Only a failure of the first policy or a program error ends the complete run."},
        "engine_version":{"type":"string"},
        "trials_total":count("Policies multiplied by conditions and trials."),
        "trials_done":count("Finished trials of all policies and conditions, and those that a failed result does not need."),
        "replans_total":count("Schedules of all pairs, with and without an MRP run, if each trial uses all extra days. The limit is 200,800,000. It never changes. Use replans_done / replans_total for a progress bar."),
        "replans_done":count("Finished schedules, those of extra days that a finished trial did not need or could not make, and those that a failed result does not make. It never falls. It jumps at the end of a trial and reaches the total with the last trial."),
        "remaining_seconds":{"type":["integer","null"],"minimum":0,"description":"Estimated rest of the calculation. Null if the run is not running or was canceled, until as many trials ended as the run has threads (or all trials, if it has fewer), and without a sign of life in the last minute. Each open trial counts with the MRP runs and schedules of its own policy until the last counted day, and with the average extra days of the ended trials of the same policy and condition. The value is never 0 while a trial is open."},
        "failed_cases":count("Results of a completed run that failed. A result is one policy in one condition."),
        "start_date":date("First simulated date."),
        "counted_from":date("First date whose results count."),
        "end_date":date("First date after the counted days. The extra days start here."),
        "sales_date":{"type":"string","enum":["promised","requested"]},
        "timezone":{"type":["string","null"],"description":"Planning time zone of the run."},
        "warm_up_days":setting,"days":setting,
        "max_extra_days":{"type":["integer","null"],"description":"Null for a run from before the extra days. Such a run ended with its counted days."},
        "trials":setting,"seed":setting,
        "first_run_id":{"type":["string","null"],"format":"uuid","description":"The run that this test of changes starts from. Null for every other run. That run can be deleted since then."},
        "orders_from":{"type":"string","enum":["live","generated"],"description":"Source of the orders. live for a run from before this choice."},
        "stock_from":{"type":"string","enum":["live","generated","none"],"description":"Source of the opening stock. live for a run from before this choice."},
        "start_preset":preset_name(),
        "data_sets":with_note(
            array(complete(json!({
                "purpose":{"type":"string","enum":["orders","stock"]},
                "id":{"type":"string","format":"uuid"},
                "name":{"type":"string","description":"The name at the start. The set can be deleted since then."}
            }))),
            "The data sets that the run uses. Empty without a data set and for a run from before this choice. A copy does not send this field.",
        )
    })
}

fn event_numbers() -> Value {
    let mut numbers = json!({});
    for event in EVENTS {
        numbers[event.key.key()] = json!({"type":"integer","minimum":1});
    }
    object(numbers, &[])
}

fn item_change() -> Value {
    let average = json!({"type":["string","null"],"description":"Average over the items with a value, rounded to six decimal places. An item with several values, for example several BOM lines, counts with their mean. Null without such an item."});
    let count = json!({"type":"integer","minimum":0});
    complete(json!({
        "setting":{"type":"string"},
        "group":{"type":"string","enum":["purchased","assembly","finished"]},
        "items":with_note(count.clone(), "Items at a site to which the setting can apply."),
        "changed":with_note(count.clone(), "Items at a site with another value than before."),
        "not_possible":with_note(count, "Items at a site that keep their planning method."),
        "average_before":average,"average_after":average
    }))
}

/// The settings of a policy that nobody wrote and that follow another setting.
fn from_default() -> Value {
    with_note(
        array(json!({"type":"string"})),
        "Keys of the settings that the user left out and whose default depends on another setting, for example release_days. If a copy leaves them out too, they follow the other setting again. Empty for a run from before this information.",
    )
}

fn detail() -> Value {
    let outcomes = reference("SimulationOutcomes");
    let mut centers = json!({
        "work_center_id":{"type":"string","format":"uuid"},
        "number":{"type":["string","null"],"description":"Number in the present catalog. Null if the work center no longer exists. The same applies to the next three fields."},
        "name":{"type":["string","null"]},
        "site_location_id":{"type":["string","null"],"format":"uuid"},
        "site":{"type":["string","null"],"description":"Number of the site."}
    });
    if let (Some(fields), Value::Object(values)) =
        (centers.as_object_mut(), statistics(WORK_CENTER_VALUES))
    {
        fields.extend(values);
    }
    let result = complete(json!({
        "condition_number":{"type":"integer","minimum":1},
        "status":{"type":"string","enum":["completed","failed"],"description":"A policy can fail in one condition. The others keep their results."},
        "error_message":{"type":["string","null"],"description":"Present for a failed result. One line of text."},
        "item_changes":array(item_change()),
        "values":or_null(complete(statistics(TRIAL_VALUES))),
        "work_centers":or_null(array(complete(centers))),
        "extra_days":with_note(or_null(complete(json!({
            "mean":decimal("Mean number of extra days of a trial."),
            "max":{"type":"integer","minimum":0,"description":"Highest number of extra days of a trial."},
            "open_lines_mean":decimal("Mean number of due lines that were still open at the end of a trial."),
            "open_lines_max":{"type":"integer","minimum":0,"description":"Highest number of due lines that were still open at the end of a trial."}
        }))), "Extra days after the counted days until each due line was shipped. Null for a failed result, and for a run from before the extra days."),
        "compared_with_first":or_null(complete(json!({
            "missed_lines":outcomes,"lines_on_time":outcomes,"lines_not_shipped":outcomes,
            "average_days_late_all":outcomes,"stock_value":outcomes,"setup_hours":outcomes
        })))
    }));
    let policy = complete(json!({
        "number":{"type":"integer","minimum":1},
        "name":{"type":"string"},
        "settings":with_note(object(policy(true), &[]), "The values that the run used."),
        "changes":with_note(object(policy_paths(true), &[]), "Only the settings that differ from the first policy. A key is the path of the setting."),
        "from_default":from_default(),
        "results":with_note(array(result), "One entry for each condition of a completed run. Otherwise empty.")
    }));
    let condition = complete(json!({
        "number":{"type":"integer","minimum":1},
        "name":{"type":"string"},
        "settings":with_note(object(changes(Place::Conditions), &[]), "The changes of the stored data."),
        "changes":with_note(object(changes(Place::Conditions), &[]), "Only the settings that differ from the first condition."),
        "event_variants":with_note(event_numbers(), "The number of the variant of each random event that is on, from 1. The values are in settings.event_variants.")
    }));
    let mut fields = summary();
    fields["warnings"] = nullable(array(json!({"type":"string"})));
    fields["warnings"]["description"] = json!(
        "Facts about the data setup that did not prevent the run, for example a last source that ends after the last plan, but within its horizon, or extra days for which no plan is possible. A completed run also has a text for each policy with lines that are still open after the last extra day, and for each policy whose extra days an error ended. Null until the run has read its data setup, and for a run whose data setup has a problem."
    );
    fields["varied"] = with_note(
        array(json!({"type":"string"})),
        "Paths of the settings that are not the same in all policies, for example item_settings.safety_stock_days.",
    );
    fields["varied_conditions"] = with_note(
        array(json!({"type":"string"})),
        "Names of the settings that are not the same in all conditions. An event with several variants has the name event_variants and its key, with a point between them.",
    );
    fields["left_out"] = json!({"type":"integer","minimum":0,"description":"Entries of vary that were equal to an earlier one."});
    fields["generated_from"] = json!({"type":["object","null"],"additionalProperties":true,"description":"What the user wrote before vary made more entries. Null without vary."});
    fields["start_from_default"] = with_note(
        array(json!({"type":"string"})),
        "Paths of the settings of the start that the user left out and whose default depends on another setting. Possible are stock_from, generated_orders.min_days, generated_orders.sales_days and generated_orders.peak_day. If a copy leaves them out too, they follow the other setting again. Empty for a run from before this information.",
    );
    fields["release"] = json!({"type":"boolean","description":"False for a run from before the settings schedule_days, release_days and released_work_dates. Its settings do not have them, and it worked with schedule_days equal to replan_days, release_days 0 and released_work_dates planned. A copy without these values gets the present defaults."});
    fields["short_production"] = json!({"type":"boolean","description":"False for a run from before the setting allow_short_production. Its settings do not have it, and it worked with allow_short_production false. A copy without this value gets the present default true, so send false for the same rules."});
    fields["conditions"] = array(condition);
    fields["settings"] = reference("SimulationStoredSettings");
    fields["policies"] = array(policy);
    let mut get = operation(
        "Read one simulation with its report.",
        complete(fields),
        &[400, 404, 422, 500],
    );
    get["parameters"] = json!([{"in":"path","name":"id","required":true,"schema":{"type":"string","format":"uuid"}}]);
    get["description"] = json!(
        "results is empty until the status is completed. A failed result has a message and no values. compared_with_first compares with the first policy in the same condition. It is null for the first policy and for a run with one trial. The answer has no single trials. Read them from the table sim_result. Above 500000 stored trial rows the report returns 422 with too_many_rows. The results of a completed run never change, so stop reading it."
    );
    get
}

fn start() -> Value {
    let mut post = write(
        "Start a simulation in the background.",
        reference("SimulationSettings"),
        json!({}),
    );
    post["description"] = json!(
        "One simulation can run in a database at a time. The service checks the settings and counts unsupported data before it answers. With generated orders it also draws them before the answer, so a catalog that cannot give these orders is a fault of the settings. If warm_up_days is omitted, it also reads the item data, which takes some seconds. Send the warm_up_days of the check to avoid this. Other problems of the data appear later as a failed run."
    );
    let responses = &mut post["responses"];
    if let Some(responses) = responses.as_object_mut() {
        responses.remove("200");
    }
    responses["202"] = response(
        "The run is stored and works.",
        JSON,
        complete(json!({
            "run_id":{"type":"string","format":"uuid"},
            "status":{"type":"string","enum":["running"]},
            "policies":{"type":"integer","minimum":1,"description":"Policies of the run, also those from vary."},
            "conditions":{"type":"integer","minimum":1,"description":"Conditions of the run with every combination of the event variants."},
            "left_out":{"type":"integer","minimum":0,"description":"Entries of vary that were equal to an earlier one."},
            "days":{"type":"integer","minimum":1},
            "warm_up_days":{"type":"integer","minimum":0},
            "orders_from":{"type":"string","enum":["live","generated","data_set"]},
            "stock_from":{"type":"string","enum":["live","generated","data_set","none"]},
            "start_preset":preset_name()
        })),
    );
    let mut busy = error_schema(409, "");
    busy["properties"]["run_id"] = json!({"type":["string","null"],"format":"uuid","description":"The run that prevents the start. Null while that run has no row yet."});
    if let Some(required) = busy["required"].as_array_mut() {
        required.push(json!("run_id"));
    }
    responses["409"] = response("Another simulation runs in this database.", JSON, busy);
    responses["422"] = response(
        "Wrong settings or unsupported data. The answer lists all of them. With more than 1,000 policies, it covers only the first 1,001.",
        JSON,
        error_schema(422, "SimulationError"),
    );
    post
}

fn no_data_set() -> Value {
    with_note(
        nullable(complete(json!({
            "id":{"type":"string","format":"uuid"},"name":{"type":"string"}
        }))),
        "The data set, if it is the source.",
    )
}

fn orders_of_check() -> Value {
    let maybe = |text: &str| nullable(json!({"type":"integer","minimum":0,"description":text}));
    let text = |text: &str| nullable(json!({"type":"string","description":text}));
    let date = |text: &str| nullable(json!({"type":"string","format":"date","description":text}));
    let center = complete(json!({
        "work_center":{"type":"string","description":"Number of the work center."},
        "name":{"type":"string"},
        "site":{"type":"string","description":"Number of the site."},
        "run_hours":text("Hours of run time."),
        "setup_hours":text("Hours of setup time, with one lot for each order period of an item."),
        "open_hours":text("Normal open hours of all stations."),
        "load_pct":text("Run and setup hours in percent of the open hours. Null without open hours."),
        "top_6_weeks_pct":text("Highest average load of six weeks in a row."),
        "top_2_weeks_pct":text("Highest average load of two weeks in a row.")
    }));
    let load = complete(json!({
        "highest_pct":text("Load of the busiest work center."),
        "work_centers":with_note(array(center), "The highest load first.")
    }));
    complete(json!({
        "from":{"type":"string","enum":["live","generated","data_set"]},
        "values":generator(Place::GeneratedOrders, "The values of the generator. Null for live orders."),
        "data_set":no_data_set(),
        "rows":maybe("Sales lines and releases that the run reads."),
        "sites":maybe("Sites with a sale."),
        "orders":maybe("Sales orders, with the earlier and later ones."),
        "lines":maybe("Sales lines, with the earlier and later ones."),
        "lines_due_in_counted_days":maybe("Sales lines with a need date in the counted days. This is lines_due of the run."),
        "lines_before_start":maybe("Sales lines with a need date before the start."),
        "lines_after_run":maybe("Sales lines with a need date after the last extra day. With generated orders, a high number is normal, because the last plans need later sales."),
        "items":maybe("Sold items. An item counts once for each site."),
        "first_need_date":date("First need date."),
        "last_need_date":date("Last need date."),
        "min_quantity":text("Smallest quantity of a line in the base unit of its item."),
        "max_quantity":text("Largest quantity of a line in the base unit of its item."),
        "top_items_pct":text("Share of the largest fifth of the items in the volume, in percent. It covers the same days as load. With few units for each line it is below top_items_percent, because each line has at least one unit."),
        "load":with_note(or_null(load), "Hours that the sales need at the work centers. For live orders, it covers the sales that are due in the counted days, and for generated orders those of the sales_days. All numbers have one decimal place.")
    }))
}

fn forecasts_of_check() -> Value {
    let date = |text: &str| nullable(json!({"type":"string","format":"date","description":text}));
    complete(json!({
        "from":{"type":"string","enum":["live","data_set","none"],"description":"Generated orders have no forecast."},
        "values":{"type":"null","description":"No generator makes forecasts yet."},
        "data_set":no_data_set(),
        "rows":nullable(json!({"type":"integer","minimum":0,"description":"Forecast rows of the scenarios that the policies use."})),
        "first_date":date("First date of these rows."),
        "last_date":date("Last date of these rows.")
    }))
}

fn stock_of_check() -> Value {
    let maybe = |text: &str| nullable(json!({"type":"integer","minimum":0,"description":text}));
    complete(json!({
        "from":{"type":"string","enum":["live","generated","data_set","none"]},
        "values":generator(Place::GeneratedStock, "The values of the generator. Null for another stock."),
        "data_set":no_data_set(),
        "rows":maybe("Items at a site and in a demand pool with units."),
        "items":maybe("Items with units. An item counts once for each site."),
        "items_without_stock":maybe("Items that the sales need and MRP plans, but that have no unit. An item counts once for each site. With generated stock, a high number is normal, because an item with a very small need often starts without a unit."),
        "value":nullable(json!({"type":"string","description":"Value at standard cost, as a decimal string."}))
    }))
}

fn check() -> Value {
    let count = |text: &str| json!({"type":"integer","minimum":0,"description":text});
    let maybe = |text: &str| nullable(count(text));
    let text = |text: &str| json!({"type":"string","description":text});
    let error = object(
        json!({
            "code":text("A code of a wrong setting as in the answer 422 of the start, or a code of data that a simulation cannot use. start_data is any other error of the data. It appears alone."),
            "field":text("Only for a wrong setting. Place of the value in the request, for example vary[0].values[1]."),
            "message":text("For a wrong setting, the text continues a sentence that starts with the field."),
            "count":{"type":"integer","minimum":1,"description":"Number of records with this problem. Absent for a wrong setting."}
        }),
        &["code", "message"],
    );
    let entry = |changes: Value| json!({"number":{"type":"integer","minimum":1},"name":{"type":"string"},"changes":changes});
    let mut policy = entry(with_note(
        object(policy_paths(false), &[]),
        "Only the settings that differ from the first policy.",
    ));
    policy["from_default"] = from_default();
    policy["settings"] = with_note(
        object(self::policy(false), &[]),
        "The values that the run would use.",
    );
    let policy = complete(policy);
    let mut condition = entry(object(changes(Place::Conditions), &[]));
    condition["event_variants"] = event_numbers();
    let case = complete(json!({
        "policy_number":{"type":"integer","minimum":1},
        "condition_number":{"type":"integer","minimum":1},
        "error_message":{"type":["string","null"],"description":"Why the changed data is not valid. This policy then fails in this condition."},
        "item_changes":array(item_change())
    }));
    let estimate = complete(json!({
        "seconds":count("Seconds of the calculation until the last counted day, without the read of the data. Extra days can add time."),
        "seconds_per_replan":text("Decimal string. Seconds of the measured run divided by the units that it really calculated. An MRP run with its schedule is one unit, and a schedule alone is 0.4 units."),
        "from_run":{"type":"string","format":"uuid","description":"The measured run, the last completed one of this program version. Another catalog makes the time wrong."},
        "from_run_threads":count("Threads of the measured run."),
        "threads":count("Threads of the new run.")
    }));
    let mut post = operation(
        "Check the settings of a simulation without a start.",
        complete(json!({
            "can_start":{"type":"boolean","description":"False with an error, or if the first policy fails in a condition."},
            "errors":with_note(array(error), "All wrong settings, or all problems of the data."),
            "warnings":with_note(array(json!({"type":"string"})), "Facts that do not prevent a start. The run also has those about the data."),
            "days":maybe("Counted days of the run. Null for a wrong value."),
            "warm_up_days":maybe("Warm-up of the run. Null if the request omits it and has a wrong setting."),
            "longest_chain_days":maybe("Longest chain of lead times in calendar days. Null if the data was not read."),
            "longest_lead_time_days":maybe("Longest lead time in calendar days of one item that the sales need. Null if the data was not read."),
            "orders":with_note(or_null(orders_of_check()), "The orders of the run. Null if a wrong setting stops the check before it knows the complete settings. The numbers are null while an error prevents them."),
            "forecasts":with_note(or_null(forecasts_of_check()), "The forecasts of the run. Null if a wrong setting stops the check before it knows the complete settings. The numbers are null while an error prevents them."),
            "stock":with_note(or_null(stock_of_check()), "The opening stock of the run. Null if a wrong setting stops the check before it knows the complete settings. The numbers are null while an error prevents them."),
            "policies":with_note(array(policy), "The policies of the run, also those from vary. Empty if a wrong setting stops the check before it knows the complete settings."),
            "conditions":with_note(array(complete(condition)), "The conditions of the run. Empty if a wrong setting stops the check before it knows the complete settings."),
            "left_out":count("Entries of vary that are equal to an earlier one."),
            "cases":with_note(nullable(array(case)), "Each policy in each condition. Null if the data was not read."),
            "trials":maybe("Trials of all policies and conditions. Null if a wrong setting stops the check before it knows the complete settings."),
            "replans":maybe("Schedules of all trials until the last counted day, with and without an MRP run. Null if a wrong setting stops the check before it knows the complete settings."),
            "mrp_runs":maybe("MRP runs of all trials until the last counted day. Null if a wrong setting stops the check before it knows the complete settings."),
            "estimate":or_null(estimate)
        })),
        &[400, 409, 413, 415, 500],
    );
    post["requestBody"] = json!({
        "required":true,"content":{(JSON):{"schema":reference("SimulationSettings")}}
    });
    post["description"] = json!(
        "Stores nothing, needs no lock and works also during a run. Wrong settings and problems of the data are a part of the answer 200. 400 means that the body is not a JSON object. The check reads the complete data, so it takes some seconds. It stops if the client leaves. A clear of the data ends it with 409, so send the check again after the clear. It cannot find an error that only a later plan has. estimate is null without a completed run of this program version."
    );
    post
}

fn setting_list() -> Value {
    let text = json!({"type":"string"});
    let maybe_text = json!({"type":["string","null"]});
    let choice = json!({"value":{"type":["string","boolean","integer"]},"label":text});
    let named = json!({"value":text,"label":text});
    let mut distribution = named.clone();
    distribution["help"] = text.clone();
    let groups = json!({"type":"string","enum":["purchased","assembly","finished"]});
    let setting = complete(json!({
        "key":text,
        "place":{"type":"string","enum":["policy","item_settings","conditions","run","generated_orders","generated_stock"],"description":"run is a field of the complete run. generated_orders and generated_stock are its objects with this name."},
        "label":with_note(text.clone(), "Name for a user. Generated names and messages use it."),
        "help":text,
        "unit":{"type":["string","null"],"description":"What a number counts: days, units or percent."},
        "type":{"type":"string","enum":["whole","decimal","flag","choice","text"]},
        "modes":with_note(array(json!({"type":"string","enum":["set","percent"]})), "Modes of a change object. Empty means a plain value."),
        "min":with_note(maybe_text.clone(), "Lowest number of set or of the plain value."),
        "max":with_note(maybe_text.clone(), "Highest number of set or of the plain value."),
        "decimal_places":{"type":["integer","null"]},
        "percent_min":maybe_text,"percent_max":maybe_text,
        "default":{"type":["string","integer","boolean","null"],"description":"The present default of a policy setting. Null means the stored value of each item, or no change."},
        "choices":nullable(array(complete(choice))),
        "groups":with_note(array(groups), "Item groups that can have their own change."),
        "needs_event":with_note(maybe_text.clone(), "Key of the event that needs a variant for this setting."),
        "vary":{"type":"boolean","description":"Whether vary accepts the setting."},
        "available":{"type":"boolean","description":"True for each setting, because a start accepts all of them."}
    }));
    let value = complete(json!({
        "path":with_note(text.clone(), "Path inside of a variant, for example days.low."),
        "label":text,"unit":text,"min":text,"max":text,"decimal_places":{"type":"integer"}
    }));
    let preset = complete(json!({
        "value":{"type":"string","enum":StartPreset::ALL.map(StartPreset::name)},
        "label":text,"help":text,
        "policy":with_note(complete(json!({"plan_capacity":{"type":"boolean"},"combine_days":{"type":"integer"}})), "The defaults of each policy in a run with generated orders, in place of the system settings."),
        "generated_orders":object(start_fields(Place::GeneratedOrders), &[]),
        "generated_stock":object(start_fields(Place::GeneratedStock), &[])
    }));
    let event = complete(json!({
        "key":text,"place":{"type":"string","enum":["event_variants"]},"label":text,"help":text,
        "note":with_note(text.clone(), "What one value is for and which numbers are normal."),
        "values":array(value)
    }));
    let mut get = operation(
        "List all settings of a simulation.",
        complete(json!({
            "groups":array(complete(named)),
            "distributions":array(complete(distribution)),
            "presets":with_note(array(preset), "Choices for the complete start. A null means that the value follows another setting, for example the counted days."),
            "holding_cost_pct":{"type":"string","description":"The present default of the start field with this name."},
            "problems":with_note(super::item_check::rules(), "The rules of GET /api/simulation/{id}/item-check in the order of their weight."),
            "settings":array(json!({"oneOf":[setting,event]}))
        })),
        &[500],
    );
    get["description"] = json!(
        "Labels, limits and defaults of the settings of the start, of a policy, of its items and of a condition, and the random events. The service uses the same list for its rules."
    );
    get
}

fn list() -> Value {
    let mut fields = summary();
    fields["policies"] = with_note(
        array(json!({"type":"string"})),
        "Names of the policies in their order.",
    );
    fields["conditions"] = with_note(
        array(json!({"type":"string"})),
        "Names of the conditions in their order.",
    );
    let mut get = operation(
        "List simulations.",
        complete(json!({
            "simulations":array(complete(fields)),
            "total":{"type":"integer","minimum":0,"description":"Matching runs before paging."}
        })),
        &[400, 500],
    );
    get["parameters"] = json!([
        {"in":"query","name":"status","schema":{"type":"string","enum":STATUSES}},
        {"in":"query","name":"sort","schema":{"type":"string","enum":["-started_at","started_at","status","-status"],"default":"-started_at"},
         "description":"Runs with the same status have the newest first."},
        {"in":"query","name":"limit","schema":{"type":"integer","minimum":1,"maximum":1000,"default":100}},
        {"in":"query","name":"offset","schema":{"type":"integer","minimum":0,"default":0}}
    ]);
    get
}

fn test_body() -> Value {
    let mut items = array(json!({"oneOf":[
        reference("SimulationItemChange"),reference("SimulationCenterChange")
    ]}));
    items["minItems"] = json!(1);
    object(
        json!({
            "policy":{"type":"integer","minimum":1,"description":"Number of the policy of the first run that the changes start from."},
            "condition":{"type":["integer","null"],"minimum":1,"description":"Number of the only condition of the test. Omit it for all conditions of the first run."},
            "items":with_note(items, "The changes must fit within 1000 cases including the base and, for several changes, the combined policy. The 200,000 item entry limit counts the selected list once per policy and each requested change once. An entry replaces the same settings of an old entry for this item or this work center."),
            "note":{"type":["string","null"]}
        }),
        &["policy", "items"],
    )
}

fn test_parameter() -> Value {
    json!([{"in":"path","name":"id","required":true,"schema":{"type":"string","format":"uuid"}}])
}

fn test_start() -> Value {
    let mut post = start();
    post["summary"] = json!("Test changes of single items in a new run.");
    post["description"] = json!(
        "Starts a run with the seed, the trials, the events, the conditions and the data setup of a completed run. Policy 1 is the selected policy without a change. One policy follows for each entry, and a last policy has all changes together. With one entry there is no last policy. A fault names the place in the request, for example items[0].order_early_days.set. 404 means an unknown run, and 409 also a first run without results."
    );
    post["parameters"] = test_parameter();
    post["requestBody"]["content"][JSON]["schema"] = test_body();
    let answer = &mut post["responses"]["202"]["content"][JSON]["schema"];
    answer["properties"]["first_run_id"] = json!({"type":"string","format":"uuid"});
    if let Some(required) = answer["required"].as_array_mut() {
        required.push(json!("first_run_id"));
    }
    post["responses"]["404"] = error(404);
    // Without results of the first run there is no run that prevents the start.
    let busy = &mut post["responses"]["409"]["content"][JSON]["schema"]["required"];
    if let Some(required) = busy.as_array_mut() {
        required.retain(|name| name != "run_id");
    }
    post
}

fn test_check() -> Value {
    let mut post = check();
    post["summary"] = json!("Check a test of changes and estimate its time.");
    post["description"] = json!(
        "Starts nothing. The body is that of the start of the test. The answer is that of the check of a simulation. An unknown item or a setting without an effect is in error_message of its case. A wrong setting of the request is the answer 422."
    );
    post["parameters"] = test_parameter();
    post["requestBody"]["content"][JSON]["schema"] = test_body();
    post["responses"]["404"] = error(404);
    post["responses"]["422"] = response(
        "Wrong settings of the test.",
        JSON,
        error_schema(422, "SimulationError"),
    );
    post
}

fn test_result() -> Value {
    let number = json!({"type":["string","null"]});
    let change = |text: &str| {
        let row = json!({"mean":number,"p10":number,"p90":number});
        with_note(complete(row), text)
    };
    let case = complete(json!({
        "condition_number":{"type":"integer","minimum":1},
        "condition":{"type":"string"},
        "error_message":{"type":["string","null"],"description":"Why there are no values."},
        "late_days":change("Days of all late lines and of all lines not shipped. Below zero is better."),
        "lines_on_time":change("Above zero is better."),
        "stock_value":change("Average value of the usable stock at estimated cost."),
        "holding_cost":change("Cost of holding this stock in the counted days.")
    }));
    let entry = json!({"oneOf":[
        reference("SimulationItemChange"),reference("SimulationCenterChange"),{"type":"null"}
    ]});
    let policy = complete(json!({
        "policy_number":{"type":"integer","minimum":2},
        "policy":{"type":"string"},
        "change":with_note(entry, "The change of the policy. Null for all changes together."),
        "conditions":array(case)
    }));
    let mut get = operation(
        "Read what the changes of a test brought.",
        complete(json!({
            "first_run_id":{"type":"string","format":"uuid"},
            "first_run_exists":{"type":"boolean"},
            "base_matches_first_run":{"type":["boolean","null"],"description":"Whether policy 1 has the results of the first run. False means that somebody changed the data since then. Null if the first run is deleted or has another engine version."},
            "holding_cost_pct":{"type":["string","null"],"description":"Percent of the stock value for one year, from the settings of the test."},
            "policies":array(policy)
        })),
        &[400, 404, 409, 422, 500],
    );
    get["parameters"] = test_parameter();
    get["description"] = json!(
        "Each value is a policy of the test minus policy 1, first in each trial and then over the trials. 409 means that the test has no results yet. 422 means that the run is no test or that it has more than 500000 stored trial rows (too_many_rows)."
    );
    get
}

fn cancel() -> Value {
    let id = json!({"type":"string","format":"uuid"});
    let mut post = operation("Cancel a simulation.", json!({}), &[400, 404, 500]);
    post["parameters"] = json!([{"in":"path","name":"id","required":true,"schema":id}]);
    post["description"] = json!(
        "The request needs no body. The run can belong to another process, for example the command wamn-sim. After the answer 202 the run always ends as canceled. This takes a few seconds, because each thread completes its present plan first. Read the detail until the status is canceled. A second request during this time gives 202 again. A cancel can pass a case write. The run waits for at most that write before removing its results. If the run already ended, the answer is 409."
    );
    let responses = &mut post["responses"];
    if let Some(responses) = responses.as_object_mut() {
        responses.remove("200");
    }
    responses["202"] = response(
        "The request is stored.",
        JSON,
        complete(json!({
            "run_id":id,
            "status":{"type":"string","enum":["running","canceled"],"description":"running while the run still stops. canceled if its process was dead, because the run then ends at once."}
        })),
    );
    let mut ended = error_schema(409, "");
    ended["properties"]["run_id"] = id;
    ended["properties"]["status"] =
        json!({"type":"string","enum":["completed","failed","canceled"]});
    responses["409"] = response(
        "The run has already ended. The answer has its status. Without a status, two transactions conflicted, so send the request again.",
        JSON,
        ended,
    );
    post
}

fn delete() -> Value {
    let ids = json!({"type":"array","items":{"type":"string","format":"uuid"}});
    let mut request = ids.clone();
    request["minItems"] = json!(1);
    request["description"] = json!(format!(
        "At most {MAX_DELETED_RUNS} different IDs. A repeated ID counts once."
    ));
    let mut post = write(
        "Delete simulations with all their results.",
        complete(json!({"ids":request})),
        complete(
            json!({"deleted":{"type":"integer","minimum":1,"description":"Number of deleted runs."}}),
        ),
    );
    post["description"] = json!(
        "Deletes completed, failed and canceled runs. One transaction deletes all of them or none. Nobody can undo it. If IDs are unknown and others are running, the answer is 404."
    );
    for (status, text) in [
        (
            404,
            "At least one run does not exist. run_ids has all unknown IDs.",
        ),
        (
            409,
            "At least one run has the status running, even with a dead process or a stored cancel. Cancel it first. run_ids has all of them. Without run_ids, two transactions conflicted, so send the request again.",
        ),
    ] {
        let mut refused = error_schema(status, "");
        refused["properties"]["run_ids"] = ids.clone();
        post["responses"][status.to_string()] = response(text, JSON, refused);
    }
    post
}

fn data_set() -> Value {
    let count = |text: &str| json!({"type":"integer","minimum":0,"description":text});
    let date = |text: &str| nullable(json!({"type":"string","format":"date","description":text}));
    complete(json!({
        "id":{"type":"string","format":"uuid","description":"The value for orders_data_set and stock_data_set."},
        "name":{"type":"string"},
        "created_at":{"type":"string","format":"date-time"},
        "bytes":count("Size of the stored rows."),
        "simulations":count("Stored simulations that name the set. After a delete, a copy of them cannot start."),
        "has_orders":{"type":"boolean","description":"Whether the set can give the orders of a run. It needs an open sales line."},
        "has_stock":{"type":"boolean","description":"Whether the set can give the stock of a run."},
        "sales_orders":count("Rows of sales orders."),
        "sales_lines":count("Rows of sales lines."),
        "forecast_rows":count("Rows of forecasts."),
        "purchase_lines":count("Rows of purchase lines."),
        "stock_rows":count("Rows of stock."),
        "transfer_lines":count("Rows of transfer lines."),
        "work_orders":count("Rows of work orders."),
        "items":count("Different items."),
        "sites":count("Different sites."),
        "first_need_date":date("First date of an open sale."),
        "last_need_date":date("Last date of an open sale."),
        "scenarios":array(json!({"type":"string"})),
        "rows_without_effect":{"type":"object","additionalProperties":{"type":"integer","minimum":1},"description":"Rows that change no plan, by table. For example a closed or complete line, a forecast of 0, or stock in inspection."}
    }))
}

fn upload() -> Value {
    let rows = json!({
        "type":"object",
        "propertyNames":{"enum":["sales_order","sales_order_line","sales_order_line_release","demand_forecast","purchase_order","purchase_order_line","purchase_order_line_release","inventory","transfer_order","transfer_order_line","work_order","work_order_operation","work_order_operation_line"]},
        "additionalProperties":{"type":"array","items":{"type":"object","additionalProperties":true}},
        "description":"Rows in the form of POST /api/import, with the numbers of the catalog. The number of an operation is the one of its work order with its line number, for example W-7-10. At most 50000 in all tables together. These fields can be omitted: type, status, subsidiary, demand_pool, the number of a line, and uom, which is then the stock unit of the item. A time can be a date such as 2026-02-03."
    });
    let file = |columns: &str, example: &str| json!({"type":"string","description":columns,"examples":[example]});
    let csv = with_note(
        nullable(object(
            json!({
                "sales":file("Required columns: sales_order, line_number, customer, site_location, item, ordered_quantity, promised_at. Optional: uom, fulfilled_quantity, requested_at, firmed_at, status. Each line is one order line and repeats the customer and the site of its order.", include_str!("../../../../examples/data-set/sales.csv")),
                "forecasts":file("Required columns: item, site_location, bucket_date, quantity. Optional: uom, scenario.", include_str!("../../../../examples/data-set/forecasts.csv")),
                "purchases":file("Required columns: purchase_order, line_number, vendor, site_location, item, ordered_quantity, promised_at. Optional: uom, received_quantity, requested_at, status. Each line is one order line and repeats the vendor and the site of its order.", include_str!("../../../../examples/data-set/purchases.csv")),
                "stock":file("Required columns: item, site_location, quantity. Optional: uom, status. Several lines of one item and site add up.", include_str!("../../../../examples/data-set/stock.csv")),
                "transfers":file("Required columns: transfer_order, line_number, src_site_location, dst_site_location, item, quantity, dispatch_at, delivery_at. Optional: uom, fulfilled_quantity, received_quantity, status. Each line is one order line and repeats the sites and the dates of its order. fulfilled_quantity has all units that left the origin, also those that arrived.", include_str!("../../../../examples/data-set/transfers.csv")),
                "work_orders":file("Required columns: work_order, site_location, item, quantity, required_completion_at. Optional: uom, built_quantity, scrapped_quantity, planned_start_at, status. Each line is one order, and quantity has its good units. A simulation takes the operations and the parts from the BOM of the make source at its start. The built units are finished. All other units start at the first operation and need all their parts.", include_str!("../../../../examples/data-set/work_orders.csv"))
            }),
            &[],
        )),
        "The texts of CSV files with the numbers of the catalog. Use UTF-8, a comma between the columns, a point in decimal numbers and dates such as 2026-02-03. The columns can have any order. The status of an order line is draft, open, closed or cancelled, and that of stock is active, inspection or defective. An empty status means open or active.",
    );
    let mut post = write(
        "Store orders and stock for simulations.",
        object(
            json!({
                "name":{"type":"string","minLength":1,"maxLength":200},
                "rows":nullable(rows),"csv":csv
            }),
            &["name"],
        ),
        json!({}),
    );
    post["description"] = json!(
        "The set is not a part of the live data, and nobody can change it later. Send either rows or csv. The service checks every row against the catalog and stores all of them or none. The body has at most 16 MiB."
    );
    let fault = complete(json!({
        "file":nullable(json!({"type":"string","description":"Name of the CSV file. Null for rows."})),
        "line":nullable(json!({"type":"integer","minimum":1,"description":"Line of the first row with this error in the file, from 1 with the header."})),
        "table":nullable(json!({"type":"string","description":"Null for an error of the file, for example a missing column."})),
        "row":nullable(json!({"type":"integer","minimum":0,"description":"Position of the first row with this error in its table, from 0."})),
        "field":{"type":"string"},
        "value":nullable(json!({"type":"string","description":"The wrong value."})),
        "count":{"type":"integer","minimum":1,"description":"Rows with the same error."},
        "message":{"type":"string"}
    }));
    let mut refused = error_schema(422, "");
    refused["properties"]["errors_total"] = json!({"type":"integer","minimum":1});
    refused["properties"]["errors"] = with_note(
        array(fault),
        "The first 500 errors. They are absent for a wrong name or a wrong number of rows.",
    );
    if let Some(responses) = post["responses"].as_object_mut() {
        responses.remove("200");
    }
    post["responses"]["201"] = response("The set is stored.", JSON, data_set());
    post["responses"]["422"] = response("Nothing was stored.", JSON, refused);
    post
}

fn list_data_sets() -> Value {
    let mut get = operation(
        "List the data sets, the newest first.",
        complete(json!({
            "data_sets":array(data_set()),"total":{"type":"integer","minimum":0}
        })),
        &[400, 500],
    );
    get["parameters"] = json!([
        {"in":"query","name":"limit","schema":{"type":"integer","minimum":1,"maximum":1000,"default":100}},
        {"in":"query","name":"offset","schema":{"type":"integer","minimum":0,"default":0}}
    ]);
    get
}

fn delete_data_sets() -> Value {
    let ids = json!({"type":"array","minItems":1,"maxItems":100,"items":{"type":"string","format":"uuid"}});
    let mut post = write(
        "Delete data sets.",
        object(json!({"ids":ids}), &["ids"]),
        complete(json!({
            "used_by_simulations":{"type":"integer","minimum":0,"description":"Stored simulations that used them. They keep their results."}
        })),
    );
    post["responses"]["404"] = response(
        "One of the sets does not exist. Nothing was deleted.",
        JSON,
        error_schema(404, ""),
    );
    post
}

fn tables_page() -> Value {
    let mut get = table_read("/api/simulation", &[], tables::SIMULATION_RESULTS);
    for param in get["parameters"].as_array_mut().into_iter().flatten() {
        if param["name"] == "run" {
            param["required"] = json!(true);
            param["description"] = json!(
                "ID of the simulation run. Without it the service returns 400. A run that is not completed has no rows."
            );
        }
    }
    if let Some(responses) = get["responses"].as_object_mut() {
        responses.remove("409");
    }
    get
}

/// Adds the paths of the simulation and their schemas.
pub(super) fn add(paths: &mut Value, all: &mut Value, types: &TableColumns) {
    schemas(all);
    paths["/api/simulation/run"]["post"] = start();
    paths["/api/simulation/check"]["post"] = check();
    paths["/api/simulation/setting"]["get"] = setting_list();
    paths["/api/simulation"]["get"] = list();
    paths["/api/simulation/{id}"]["get"] = detail();
    paths["/api/simulation/{id}/cancel"]["post"] = cancel();
    paths["/api/simulation/{id}/test"] = json!({"get":test_result(),"post":test_start()});
    paths["/api/simulation/{id}/test/check"]["post"] = test_check();
    for path in [
        "/api/simulation/run",
        "/api/simulation/check",
        "/api/simulation/{id}/test",
        "/api/simulation/{id}/test/check",
    ] {
        let post = &mut paths[path]["post"];
        post["requestBody"]["description"] = json!(
            "The body can have up to 16 MB (16,777,216 bytes). The run can have up to 200,800,000 schedules including all trials, warm-up and extra days. A new run allows up to 200,000 entries in item_settings.items. Changes for a group or for all items do not count. For vary, count all written entries. Add the first policy’s entry count times the number of new policies. For a test, multiply the selected policy’s entry count by the number of test policies. Include the base, each separate policy and the combined policy if present. Add each requested change once, including updates and work center changes."
        );
        post["responses"]["413"] = error(413);
    }
    paths["/api/simulation/delete"]["post"] = delete();
    paths["/api/simulation/data-set"] = json!({"get":list_data_sets(),"post":upload()});
    paths["/api/simulation/data-set/delete"]["post"] = delete_data_sets();
    super::metric::add(paths, all);
    super::item_check::add(paths);
    let page = &mut paths["/api/simulation/table/{table}"];
    page["get"] = tables_page();
    super::calls::list_columns(page, tables::SIMULATION_RESULTS, all, types);
}
