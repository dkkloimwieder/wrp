//! List and read of the metrics of a simulation, from the registry.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use wamn_sim::metric::{
    DEFAULT_CLASSES, DEFAULT_METRIC_LIMIT, DEFAULT_TRIAL_CLASSES, DifferenceType, Dimension,
    DimensionType, DistributionForm, LateClass, MAX_CLASSES, MAX_DIMENSIONS, MAX_GROUP_DIMENSIONS,
    MAX_GROUPS, MAX_METRIC_LIMIT, MAX_METRICS, MIN_CLASSES, MetricFaultCode, MetricStatistic,
    measures,
};

use super::calls::{JSON, error_schema, operation, response};
use super::{array, complete, nullable, object, reference};

fn with_note(mut schema: Value, text: &str) -> Value {
    schema["description"] = json!(text);
    schema
}

fn text(note: &str) -> Value {
    json!({"type":"string","description":note})
}

fn metric_keys() -> Vec<&'static str> {
    measures().map(|metric| metric.key).collect()
}

fn dimension_keys() -> Vec<&'static str> {
    Dimension::ALL
        .into_iter()
        .filter(|d| *d != Dimension::BaseUnit)
        .map(Dimension::key)
        .collect()
}

fn statistic_keys() -> Vec<&'static str> {
    MetricStatistic::ALL.map(MetricStatistic::key).to_vec()
}

fn unit() -> Value {
    json!({"type":"string","enum":["money","money_per_unit","money_days","days","hours","percent","count","item_unit","jobs"],
           "description":"money is the one currency of the catalog. money_per_unit is catalog currency per base unit. money_days is money times calendar days. item_unit is the base unit of the item, with the symbol saved by the run when available."})
}

fn difference_keys() -> Vec<&'static str> {
    DifferenceType::ALL.map(DifferenceType::key).to_vec()
}

fn total_statistic_keys() -> Vec<&'static str> {
    let keys = measures().flat_map(|metric| metric.total_statistics());
    let keys: BTreeSet<_> = keys.map(|row| row.key()).collect();
    keys.into_iter().collect()
}

fn unit_keys() -> Vec<String> {
    let units = measures().flat_map(|metric| metric.count_by());
    let key = |unit: &[Dimension]| {
        let keys: Vec<_> = unit.iter().map(|row| row.key()).collect();
        keys.join(",")
    };
    let keys: BTreeSet<_> = units
        .map(key)
        .chain([Dimension::ItemType.key().to_owned()])
        .collect();
    keys.into_iter().collect()
}

fn form_keys() -> [&'static str; 2] {
    DistributionForm::ALL.map(DistributionForm::key)
}

fn better() -> Value {
    nullable(
        json!({"type":"string","enum":["lower","higher"],"description":"The better direction. Null if it depends on the view."}),
    )
}

fn date_basis() -> Value {
    nullable(
        json!({"type":"string","enum":["calendar_day","need_date","shipment_date","completion_date","order_date","receipt_date","arrival_date","loss_date","plan_date","supply_date"],
           "description":"Meaning of day, week and month. calendar_day is the day of the simulation. need_date is the date on which the customer needs the goods. Purchases use order_date for placement, receipt_date for the first promise and arrival_date for money. Orders use order_date for placement. Setup uses the calendar day of operation start. Reduced orders use the calendar day of the first reduction. Jobs use completion_date and scrapped value uses loss_date. plan_date is the date of the new plan. supply_date is the completion date of a job or the arrival date of a purchase or transfer. Null means no date."}),
    )
}

fn value_type() -> Value {
    json!({"type":"string","enum":["number","date","id","class"]})
}

fn schemas(schemas: &mut Value) {
    let keys = |values: Vec<&str>, note: &str| {
        with_note(array(json!({"type":"string","enum":values})), note)
    };
    schemas["SimulationMetric"] = complete(json!({
        "key":{"type":"string","enum":metric_keys()},
        "label":{"type":"string"},
        "unit":unit(),
        "description":{"type":"string"},
        "better":better(),
        "date_basis":date_basis(),
        "dimensions":keys(dimension_keys(), "Possible dimensions for by and for filters. With run, only those that this run can answer."),
        "required":keys(dimension_keys(), "Each of them must be in by, or must have a filter with exactly one value. With run, it contains condition if the run has more than one."),
        "single_value":keys(dimension_keys(), "If one of them has a filter with several values, it must be in by, because their sum is not exact. For example, two work centers can share the stops of one station."),
        "statistics":keys(statistic_keys(), "Possible values of stat."),
        "total_statistics":keys(total_statistic_keys(), "More possible values of stat, only if by has nothing except policy and condition. distance_to_best also needs policy in by, and it is not possible with a base or with the filter trial."),
        "count_by":with_note(array(json!({"type":"string","enum":unit_keys()})), "Possible values of count_by for GET /api/simulation/{id}/metric/distribution. With run, only those that this run can answer."),
        "differences":keys(difference_keys(), "Possible types of a difference to a base."),
        "available":{"type":["boolean","null"],"description":"Whether the run can answer the metric. Null without run."},
        "reason":{"type":["string","null"],"description":"What the run did not store. Present if at least one dimension is missing."}
    }));
    let mut choice = schemas["SimulationMetric"]["properties"].clone();
    choice["key"] = text("Unit key within this measure.");
    let display = json!({
        "unit_text":{"type":["string","null"]},
        "digits":{"type":"integer","minimum":0},
        "percent":{"type":"boolean"},
        "aggregation":{"type":"string","enum":["sum","time_average","ratio","maximum","distinct","constant"]}
    });
    for (key, value) in display.as_object().into_iter().flatten() {
        choice[key] = value.clone();
    }
    choice["filters"] = array(json!({"type":"string"}));
    choice["numerator"] = text("Amount used for the value.");
    choice["base"] = nullable(text("Divisor for a ratio."));
    choice["requires_same_unit"] = json!({"type":"boolean"});
    schemas["SimulationMetricUnit"] = complete(choice);
    schemas["SimulationMetricUnit"]["properties"]["unavailable_cases"] = array(complete(json!({
        "policy":{"type":"integer","minimum":1},"condition":{"type":"integer","minimum":1},"reason":{"type":"string"}
    })));
    schemas["SimulationBaseUnit"] = complete(
        json!({"id":{"type":"string","format":"uuid"},"code":{"type":"string"},"symbol":{"type":["string","null"]}}),
    );
    schemas["SimulationMetricUnit"]["properties"]["unavailable_dimensions"] =
        json!({"type":"object","additionalProperties":{"type":"string"}});
    let metric = &mut schemas["SimulationMetric"]["properties"];
    metric["default_unit"] = text("Default unit key. Returned with units=true.");
    metric["units"] = array(reference("SimulationMetricUnit"));
    metric["filters"] = array(json!({"type":"string"}));
    let label = |key: Vec<&str>| {
        complete(json!({"key":{"type":"string","enum":key},"label":{"type":"string"}}))
    };
    let mut dimension = label(Dimension::ALL.map(Dimension::key).to_vec());
    dimension["properties"]["type"] = value_type();
    dimension["properties"]["filters"] =
        with_note(array(json!({"type":"string"})), "Names of the parameters.");
    dimension["required"] = json!(["key", "label", "type", "filters"]);
    schemas["SimulationMetricList"] = complete(json!({
        "metrics":array(reference("SimulationMetric")),
        "dimensions":array(dimension),
        "statistics":array(label(statistic_keys())),
        "differences":with_note(array(label(difference_keys())), "Types of a difference to a base. by_trial first takes the difference of each trial and then the statistics of these differences. of_statistics takes the difference of the two statistics. Always show the label, because the numbers differ."),
        "forms":with_note(array(label(form_keys().to_vec())), "How a distribution uses its base. shares compares the share of each class. differences puts the difference of each unit into classes."),
        "max_metrics":{"type":"integer"},
        "max_dimensions":{"type":"integer"}
    }));

    let member = object(
        json!({
            "partial":{"type":"boolean","description":"True if the selected dates leave out days of this calendar period."},
            "value":{"type":["integer","string"],"description":"The value in the rows."},
            "label":text("Number or name to show. A deleted record has its ID."),
            "name":{"type":["string","null"],"description":"Name of the record, if it has one apart from its number."},
            "details":{"type":["object","null"],"additionalProperties":true,"description":"More facts. A policy and a condition have their settings with the names and types of the start request, but without name. An item has unit, and a work center has site. A sales line has order, item, item_name, site, customer, customer_name, need_date, quantity and unit. Its quantity is null if the shown conditions have different quantities. Extended reads leave the unit of an item or line null when the historical symbol is unknown."}
        }),
        &["value", "label", "name", "details"],
    );
    schemas["SimulationMetricDimension"] = complete(json!({
        "key":{"type":"string","enum":Dimension::ALL.map(Dimension::key)},
        "label":{"type":"string"},
        "type":value_type(),
        "members":{"type":["array","null"],"items":member,"description":"The text of each value on this page. Extended date members include partial. Trial and original date dimensions have null members. late_class always has all classes from early to late."}
    }));
    let number = |note: &str| json!({"type":["string","null"],"description":note});
    schemas["SimulationMetricValues"] = with_note(
        object(
            json!({
                "value":number("Value of the trial. Only with trial in by."),
                "mean":number("Mean over the trials, rounded to six decimal places."),
                "min":number("Lowest value of a trial."),
                "p10":number("Value at 10 percent. Of n sorted values, the number ceil(0.1 * n)."),
                "p25":number("Value at 25 percent."),
                "p50":number("Value at 50 percent."),
                "p75":number("Value at 75 percent."),
                "p90":number("Value at 90 percent."),
                "max":number("Highest value of a trial."),
                "sum":number("Sum over the trials."),
                "count":{"type":"integer","minimum":0,"description":"Trials with a value."},
                "mean_low":number("Low end of the 95 percent range of the mean. It says how exact the mean is, and not where a single trial lies. Null below 5 trials with a value."),
                "mean_high":number("High end of the 95 percent range of the mean."),
                "distance_to_best":number("Distance of the mean to the best mean of the selected policies in the same condition. Never below 0.")
            }),
            &[],
        ),
        "The requested statistics. Numbers are decimal strings, also counts of records. Only trials with a value count. If no trial has one, the numbers are null.",
    );
    let by = Dimension::ALL
        .into_iter()
        .filter(|d| *d != Dimension::BaseUnit)
        .map(|row| {
            let schema = match row.value_type() {
                DimensionType::Number => json!({"type":"integer","minimum":1}),
                DimensionType::Date => json!({"type":"string","format":"date"}),
                DimensionType::Id => json!({"type":"string","format":"uuid"}),
                DimensionType::Class if !row.activity_classes().is_empty() => {
                    json!({"type":"string","enum":row.activity_classes()})
                }
                DimensionType::Class if row == Dimension::ItemType => {
                    json!({"type":"string","enum":["finished","assembly","purchased"]})
                }
                DimensionType::Class => {
                    json!({"type":"string","enum":LateClass::ALL.map(LateClass::key)})
                }
            };
            (row.key().to_owned(), schema)
        });
    let by = object(Value::Object(by.collect()), &[]);
    let values =
        measures().map(|metric| (metric.key.to_owned(), reference("SimulationMetricValues")));
    let values = object(Value::Object(values.collect()), &[]);
    let part = |note: &str| {
        let note = format!("{note} Only with a base. Null if the base has no results.");
        nullable(with_note(values.clone(), &note))
    };
    let numbered = complete(json!({
        "value":{"type":"integer","minimum":1},
        "label":{"type":"string"}
    }));
    schemas["SimulationMetricHead"] = complete(json!({
            "key":{"type":"string","enum":metric_keys()},
            "label":{"type":"string"},
            "unit":unit(),
            "better":better(),
            "date_basis":date_basis(),
            "difference_unit":nullable(json!({"type":"string","enum":["money","money_per_unit","money_days","days","hours","percent_points","count","item_unit","jobs"],"description":"Unit of rows[].difference. From 80 to 90 percent are 10 points and not 10 percent. Null without a base."}))
    }));
    let head = &mut schemas["SimulationMetricHead"]["properties"];
    head["unit_key"] = text("Selected unit key for an extended read.");
    for (key, value) in display.as_object().into_iter().flatten() {
        head[key] = value.clone();
    }
    schemas["SimulationMetricBase"] = complete(json!({
        "policy":nullable(numbered.clone()),
        "condition":nullable(numbered),
        "difference":{"type":"string","enum":difference_keys()},
        "trials":{"type":"integer","minimum":0,"description":"Number of compared trials."}
    }));
    let base = with_note(
        json!({"anyOf":[reference("SimulationMetricBase"), {"type":"null"}]}),
        "What the differences compare the rows with. A null policy or condition means that each row has the base in its own policy or condition. Null without a base.",
    );
    let side = || json!({"type":"string","enum":["shown","base"]});
    schemas["SimulationMetricFailedCase"] = complete(json!({
        "policy":{"type":"integer","minimum":1},
        "condition":{"type":"integer","minimum":1},
        "side":with_note(side(), "shown: the case has no rows. base: the rows that it is the base of have no difference."),
        "error_message":{"type":"string"}
    }));
    schemas["SimulationLinesWithoutCost"] = complete(json!({
        "side":side(),
        "policy":{"type":"integer","minimum":1},
        "condition":{"type":"integer","minimum":1},
        "lines":{"type":"integer","minimum":1}
    }));
    let without_cost = with_note(
        array(reference("SimulationLinesWithoutCost")),
        "Sales lines without an estimated cost in each policy and condition. The values leave them out. Only with a metric that needs the value of the sales lines.",
    );
    schemas["SimulationBestPolicies"] = complete(json!({
        "metric":{"type":"string","enum":metric_keys()},
        "policies":{"type":"integer","minimum":0,"description":"Number of policies with a mean."},
        "best":with_note(array(complete(json!({
            "condition":{"type":"integer","minimum":1},
            "policy":{"type":"integer","minimum":1},
            "mean":{"type":["string","null"]}
        }))), "The policy with the best mean in each condition. Of several equal ones, it is the one with the lowest number."),
        "largest":with_note(array(complete(json!({
            "policy":{"type":"integer","minimum":1},
            "distance":{"type":["string","null"],"description":"The largest distance over the selected conditions. Null if the policy has no mean in one of them."},
            "condition":{"type":["integer","null"],"minimum":1,"description":"The first condition with this distance."}
        }))), "One entry for each selected policy, the smallest distance first.")
    }));
    distribution_schemas(schemas, &base, &without_cost, &by);
    schemas["SimulationMetricAnswer"] = object(
        json!({
            "metrics":with_note(array(reference("SimulationMetricHead")), "The requested metrics in their order. One answer can mix several date bases."),
            "statistics":with_note(array(json!({"type":"string"})), "Names of the values in each row. With trial in by, only value."),
            "dimensions":with_note(array(reference("SimulationMetricDimension")), "The dimensions of by in their order."),
            "filters":with_note(array(reference("SimulationMetricDimension")), "Each other dimension with a filter, for a title."),
            "base":base,
            "failed":with_note(array(reference("SimulationMetricFailedCase")), "The selected policies and conditions without results, and bases without results. The selected ones have no rows. A missing row of a count means 0 only for the others."),
            "rows":array(object(json!({
                "by":by,
                "base_unit":reference("SimulationBaseUnit"),
                "coverage_basis":{"type":"object","description":"Basis of days of supply by measure. Value uses estimated costs on both sides.","additionalProperties":{"type":"string","enum":["quantity","value"]}},
                "base_units":{"type":"object","additionalProperties":reference("SimulationBaseUnit")},
                "values":values.clone(),
                "base":part("The same values of the base."),
                "difference":part("The shown values minus those of the base. If better is lower, a value below zero is good. count is the number of trials with a difference, and only with by_trial."),
                "percent":part("The difference in percent of the amount of the base. With by_trial, sum has the sum of the base as its base and all other statistics have the mean of the base, both only from the compared trials. With of_statistics, each statistic has the same statistic of the base. Null if the base is 0. It never has count.")
            }), &["by", "values"])),
            "total":{"type":"integer","minimum":0,"description":"Rows of all pages."},
            "best":with_note(array(reference("SimulationBestPolicies")), "The best policies of each metric. Only with the statistic distance_to_best."),
            "without_cost":without_cost
        }),
        &[
            "metrics",
            "statistics",
            "dimensions",
            "filters",
            "base",
            "failed",
            "rows",
            "total",
        ],
    );
    schemas["SimulationMetricError"] = complete(json!({
        "code":{"type":"string","enum":MetricFaultCode::ALL},
        "field":text("Name of the parameter."),
        "metric":{"type":["string","null"],"description":"The metric that does not support the request."},
        "message":text("A sentence for the user."),
        "allowed":nullable(array(json!({"type":"string"})))
    }));
}

fn distribution_schemas(schemas: &mut Value, base: &Value, without_cost: &Value, by: &Value) {
    let number = |note: &str| json!({"type":["string","null"],"description":note});
    schemas["SimulationShare"] = with_note(
        complete(json!({
            "mean":number("Mean over the trials, rounded to six decimal places."),
            "p10":number("Value at 10 percent. Null if count_by is trial."),
            "p90":number("Value at 90 percent. Null if count_by is trial.")
        })),
        "A share in percent, or a difference of two shares in percent points.",
    );
    let share = |note: &str| {
        with_note(
            json!({"anyOf":[reference("SimulationShare"), {"type":"null"}]}),
            note,
        )
    };
    let class = object(
        json!({
            "key":text("Key of the class."),
            "units":text("Mean number of units in the class for each trial. If count_by is trial, the number of trials."),
            "share":share("Percent of the units in the class. Null if no trial has a unit."),
            "at_or_above":share("Percent of the units in this class and in all later ones. Null for the differences of the days late of lines, because their classes have no order."),
            "base_share":share("The same share of the base. Only with form shares."),
            "base_at_or_above":share("The same share of the base. Only with form shares."),
            "difference":share("share minus base_share in each trial. Only with form shares."),
            "difference_at_or_above":share("at_or_above minus base_at_or_above in each trial. Only with form shares.")
        }),
        &["key", "units", "share", "at_or_above"],
    );
    let target = object(
        json!({
            "value":text("The target."),
            "beyond":{"type":["string","null"],"enum":["above","below",null],"description":"The bad side. Null if the metric has no better direction."},
            "above":share("Percent of the units with a value above the target. A line that did not ship is always above it."),
            "below":share("Percent of the units with a value below the target."),
            "base_above":share("The same share of the base. Only with form shares."),
            "base_below":share("The same share of the base. Only with form shares."),
            "difference_above":share("above minus base_above in each trial. Only with form shares."),
            "difference_below":share("below minus base_below in each trial. Only with form shares.")
        }),
        &["value", "beyond", "above", "below"],
    );
    let row = object(
        json!({
            "by":by,
            "trials":{"type":"integer","minimum":0,"description":"Trials with a value. If it is 0, all shares are null."},
            "units":text("Mean number of units with a value in such a trial."),
            "left_out_months":{"type":"integer","minimum":0,"description":"Incomplete months omitted from counts of monthly sums. Only on extended reads."},
            "left_out_weeks":{"type":"integer","minimum":0,"description":"Weeks with fewer than 7 counted days. A sum or a number of lines leaves them out."},
            "units_without_base":text("Mean number of units for each trial that only one side has. Only with form differences."),
            "classes":array(class),
            "target":nullable(target)
        }),
        &[
            "by",
            "trials",
            "units",
            "left_out_weeks",
            "classes",
            "target",
        ],
    );
    schemas["SimulationDistribution"] = object(
        json!({
            "metric":reference("SimulationMetricHead"),
            "base_unit":reference("SimulationBaseUnit"),
            "count_by":with_note(array(json!({"type":"string","enum":dimension_keys()})), "The counted unit."),
            "form":{"type":["string","null"],"enum":[form_keys()[0], form_keys()[1], null],"description":"How the answer uses the base. Null without one."},
            "base":base,
            "classes":with_note(array(complete(json!({
                "key":text("Key of the class in the rows."),
                "from":number("Lower limit. It is in the class, but not if the class before it is the one of this number. Null if the class is open."),
                "to":number("Upper limit. It is not in the class, but if it is equal to from, the class has only this number. Null if the class is open."),
                "label":text("Text to show.")
            }))), "The classes from low to high. Empty if no policy has a value."),
            "limits":nullable(with_note(array(json!({"type":"string"})), "The complete list of the limits. Send it with commas as limits to get the same classes again. Null for sales lines by days late, because their classes are fixed.")),
            "whole_numbers":{"type":"boolean","description":"Whether every value is a whole number. Then the labels name the numbers in the class, such as 5 to 9 for from 5 and to 10."},
            "dimensions":with_note(array(reference("SimulationMetricDimension")), "The dimensions of by in their order."),
            "filters":with_note(array(reference("SimulationMetricDimension")), "Each other dimension with a filter, for a title."),
            "failed":with_note(array(reference("SimulationMetricFailedCase")), "The selected policies and conditions without results, and bases without results. The selected ones have no rows."),
            "without_cost":without_cost,
            "rows":array(row)
        }),
        &[
            "metric",
            "count_by",
            "form",
            "base",
            "classes",
            "limits",
            "whole_numbers",
            "dimensions",
            "filters",
            "failed",
            "rows",
        ],
    );
}

fn list() -> Value {
    let mut get = operation(
        "List the metrics of a simulation.",
        reference("SimulationMetricList"),
        &[400, 404, 500],
    );
    get["parameters"] = json!([{"in":"query","name":"units","schema":{"type":"boolean","default":false},"description":"Include all measures and the choices for each unit."},{"in":"query","name":"run","schema":{"type":"string","format":"uuid"},
        "description":"ID of a simulation run. The list then has only what this run can answer. A run that is not completed has available false for every metric."}]);
    get["description"] = json!(format!(
        "A request for GET /api/simulation/{{id}}/metric is possible if it follows six rules. \
         It has from 1 to {MAX_METRICS} metrics. \
         It has from 1 to {MAX_DIMENSIONS} dimensions in by, and each metric has all of them and all dimensions of the filters. \
         Each required dimension must be grouped, counted or fixed to one value. \
         A dimension of single_value whose filter has several values is in by. \
         With trial in by, there is no stat. \
         Otherwise each metric has every statistic of stat. \
         The statistics of total_statistics need by without any dimension except policy and condition."
    ));
    get
}

fn read() -> Value {
    let mut get = operation(
        "Read metrics of a completed simulation.",
        reference("SimulationMetricAnswer"),
        &[400, 404, 409, 500],
    );
    let keys = |name: &str, required: bool, values: Vec<&str>, note: &str| {
        json!({"in":"query","name":name,"required":required,"style":"form","explode":false,
               "schema":array(json!({"type":"string","enum":values})),"description":note})
    };
    let mut parameters = vec![
        json!({"in":"path","name":"id","required":true,"schema":{"type":"string","format":"uuid"}}),
        json!({"in":"query","name":"unit","style":"form","explode":false,"schema":array(json!({"type":"string","minLength":1})),"description":"One unit for all measures or one per measure in metric order. Use default for the usual unit."}),
        keys(
            "metric",
            true,
            metric_keys(),
            "Keys of the metrics with commas.",
        ),
        keys(
            "by",
            true,
            dimension_keys(),
            "Dimensions that separate the rows, with commas.",
        ),
        keys(
            "stat",
            false,
            statistic_keys(),
            "Statistics over the trials with commas. The default is mean. Not possible with trial in by. mean_low, mean_high and distance_to_best are only possible if by has nothing except policy and condition.",
        ),
    ];
    parameters.extend(filters());
    parameters.extend([
        base_policy(),
        base_condition(),
        json!({"in":"query","name":"difference","schema":{"type":"string","enum":difference_keys(),"default":DifferenceType::default().key()},
            "description":"Type of the difference. Only with a base. With trial in by, only by_trial is possible."}),
        json!({"in":"query","name":"sort","style":"form","explode":false,"schema":array(json!({"type":"string"})),
            "description":"Dimensions of by, or a metric and a statistic such as missed_lines.mean. With trial in by, the statistic is value. With a base also difference.missed_lines.mean and percent.missed_lines.mean. A minus sign in front sorts from high to low. Missing values come last. The default is the order of by."}),
        json!({"in":"query","name":"limit","schema":{"type":"integer","minimum":1,"maximum":MAX_METRIC_LIMIT,"default":DEFAULT_METRIC_LIMIT}}),
        json!({"in":"query","name":"offset","schema":{"type":"integer","minimum":0,"default":0}}),
    ]);
    get["parameters"] = json!(parameters);
    get["description"] = json!(
        "For each group, the service first calculates one value for each trial and then the statistics over these values. \
         It never calculates a statistic from another statistic. Only distance_to_best compares the means of the policies. The best value of each trial contains luck, so the distance does not use it. \
         With sales releases, open_late_lines supports lines, quantity, value, orders and each with _pct. Weight daily balances and cumulative due amounts by elapsed seconds before division. Each period has one vote in a distribution of overdue percentages. The measure shipped_goods uses value, quantity or distinct lines by shipment day. Round each site and day subtotal of shipped value to six places before adding them. Both support customer, item, site, order, line and all calendar periods. \
         late_reasons gives days, days_pct and distinct lines by first need date. All reasons remain in the base. Distinct lines keep partial periods. item_orders gives orders, quantity, average_size, setup_hours and setup_cost. reduced_orders gives orders and orders_pct of distinct eligible jobs and transfers. The share needs both order recordings in one completed case. Each recording has a separate limit. Allow 4000000 line bookings and 8000000 each for order values and intervals. \
         plan_changes uses quantity or planned_pct of previously visible receipts. Zero plan quantities keep their saved base unit. Select a unit for trial item supply costs. New trial statistics allow 500000 rows before pagination. Only selected trials supply order and supply groups when counting policies or conditions. Hidden trials still set automatic class limits. The original undated requests keep pooled answers. Use value, estimate_pct or per_unit for all three supply measures. item_supply_standard_cost also has quantity. item_supply_cost also has actual_value and actual_per_unit with parts at actual cost. cause_source_received uses estimated receipts for estimate_pct. Unit prices need a common base unit. Read at most 40000000 plan entries and 8000000 active supplies. \
         Stock supports value, quantity, stock_pct and days_of_supply with any grouping by item, site and item_type. Coverage uses demand from all pools including warm-up. Mixed units use estimated values for coverage. Quantities need one saved base unit per group and one per distribution axis. For distance_to_best, policies in each condition need the same unit. Older runs can give stock_value by item for recorded weeks. Time cost uses the saved labor and overhead rates. \
         Daily station records give free hours, waiting hours and stops in open hours as hours, open_pct or cost. For waiting hours use average_queue for waits per open station hour. Older records keep weeks. For vendor_average_days_late, highest_days includes missing deliveries through the first day after close. All five job cost differences, scrapped value and loss value support site and calendar periods. \
         Extended reads use calendar months in the planning timezone. Filters select dates before grouping. Week and month together give the exact intersection. A weekly total cannot give a month. A monthly sum includes zero for a period without events. The costs of completed jobs are sums over the days, so a day without a completed job has 0. For a count, a missing row means 0, but not for a policy and condition in failed. \
         With several metrics, a metric without a fact in the group has 0 for a count, a cost of completed jobs or a cost of supplied units, and null for all others. \
         With base_policy or base_condition, each row also has the values of its base and the differences. \
         The filters policy and condition select only the shown rows, and all others apply to both sides. \
         A group of only one side also has a row. A count, a cost of completed jobs and a cost of supplied units then have 0 on the other side, and all others have no difference. \
         In a difference in each trial, average_days_late, average_days_late_all and max_days_late have 0 days for a trial whose due lines all shipped on time. If no line shipped late and a line did not ship, average_days_late and max_days_late have no difference. Then compare average_days_late_all. \
         New groupings, comparisons and daily item or work center reads allow at most 500000 rows before pagination. Above it, the error is too_many_rows. \
         Without a base the source limits per table are 400000 day values, 300000 site day values, 4000000 sales line values and 40000000 vendor, undated work center, item cost or old weekly stock values. Above a limit the error is too_many_rows. Daily item and work center pages keep their row limit. \
         A record that does not exist gives total 0. \
         A run that is not completed gives 409."
    );
    get["responses"]["422"] = response(
        "The request is well formed, but this combination is not possible. The answer lists every fault.",
        JSON,
        error_schema(422, "SimulationMetricError"),
    );
    get
}

fn base_policy() -> Value {
    json!({"in":"query","name":"base_policy","schema":{"type":"integer","minimum":1},
        "description":"Compares each row with the row of this policy and the same other dimensions. Without base_condition, the base has the condition of the row."})
}

fn base_condition() -> Value {
    json!({"in":"query","name":"base_condition","schema":{"type":"integer","minimum":1},
        "description":"Compares each row with the row of this condition. Without base_policy, the base has the policy of the row."})
}

/// Returns the parameters that select values of the dimensions.
fn filters() -> Vec<Value> {
    let mut parameters = Vec::new();
    for dimension in Dimension::ALL {
        let row = dimension;
        let item = match dimension.value_type() {
            DimensionType::Number => json!({"type":"integer","minimum":1}),
            DimensionType::Date => json!({"type":"string","format":"date"}),
            DimensionType::Id => json!({"type":"string","format":"uuid"}),
            DimensionType::Class if !row.activity_classes().is_empty() => {
                json!({"type":"string","enum":row.activity_classes()})
            }
            DimensionType::Class if row == Dimension::ItemType => {
                json!({"type":"string","enum":["finished","assembly","purchased"]})
            }
            DimensionType::Class => {
                json!({"type":"string","enum":LateClass::ALL.map(LateClass::key)})
            }
        };
        for (place, name) in dimension.filters().iter().enumerate() {
            let mut parameter = json!({"in":"query","name":name});
            if place == 0 {
                parameter["style"] = json!("form");
                parameter["explode"] = json!(false);
                parameter["schema"] = array(item.clone());
                parameter["description"] = json!(match dimension {
                    Dimension::BaseUnit =>
                        "Filter by the historical base unit UUID. This filter cannot group rows.",
                    Dimension::ItemType =>
                        "Type of the item at the selected site. A transfer follows the origin.",
                    Dimension::Trial => "Calculates the statistics only over these trials.",
                    Dimension::Month => "Use the first day of each calendar month.",
                    Dimension::Week => "Only these weeks. The date of a week is its Monday.",
                    _ => "Only these values, with commas.",
                });
            } else {
                parameter["schema"] = item.clone();
                parameter["description"] = json!(if dimension == Dimension::Month {
                    "Inclusive limit. Use the first day of a calendar month."
                } else if place == 1 {
                    "First date, included."
                } else {
                    "Last date, included."
                });
            }
            parameters.push(parameter);
        }
    }
    parameters
}

fn distribution() -> Value {
    let mut get = operation(
        "Read how often the value of a metric is high or low.",
        reference("SimulationDistribution"),
        &[400, 404, 409, 500],
    );
    let list = |name: &str, required: bool, items: Value, note: &str| {
        json!({"in":"query","name":name,"required":required,"style":"form","explode":false,
               "schema":array(items),"description":note})
    };
    let one = |name: &str, required: bool, schema: Value, note: &str| json!({"in":"query","name":name,"required":required,"schema":schema,"description":note});
    let dimension = || json!({"type":"string","enum":dimension_keys()});
    let mut parameters = vec![
        json!({"in":"path","name":"id","required":true,"schema":{"type":"string","format":"uuid"}}),
        one(
            "unit",
            false,
            json!({"type":"string","minLength":1}),
            "Unit key for the horizontal axis. See the list with units=true.",
        ),
        one(
            "metric",
            true,
            json!({"type":"string","enum":metric_keys()}),
            "Key of the metric.",
        ),
        list(
            "count_by",
            true,
            dimension(),
            "Count any dimension of the selected unit with trial data. Count trial alone. A work center can also pair with a day, week or month. A counted period must fit inside its group.",
        ),
        list(
            "by",
            false,
            dimension(),
            &format!(
                "Up to {MAX_GROUP_DIMENSIONS} dimensions that separate the rows, with commas. With a work center and a period in count_by, use up to five. Leave trial out of by."
            ),
        ),
    ];
    parameters.extend(filters());
    parameters.extend([
        base_policy(),
        base_condition(),
        one(
            "form",
            false,
            json!({"type":"string","enum":form_keys(),"default":form_keys()[0]}),
            "How to use the base. shares takes the share of each class minus the share of the base in each trial. differences takes the value of each unit minus the value of the same unit of the base, and then the classes of these differences.",
        ),
        one(
            "classes",
            false,
            json!({"type":"integer","minimum":MIN_CLASSES,"maximum":MAX_CLASSES}),
            &format!("Most closed classes. The default is {DEFAULT_CLASSES}, and {DEFAULT_TRIAL_CLASSES} for count_by=trial. The class of the number 0 and the one next to it can come in addition. Not together with limits."),
        ),
        list(
            "limits",
            false,
            json!({"type":"string"}),
            "Limits of the classes: rising numbers with commas. Each is the border of two classes. The same number two times is a class with only this number. The word open as the first or last entry adds an open class at this end. The answer always adds an open class for a value outside.",
        ),
        one(
            "target",
            false,
            json!({"type":"string"}),
            "A decimal number. Each row then has the shares above and below it, from the values and not from the classes.",
        ),
    ]);
    get["parameters"] = json!(parameters);
    get["description"] = json!(format!(
        "First each counted unit has one value in each trial. Then each trial has the percent of its units in each class. Then come the statistics over the trials. \
         For an average over time, such as the stock value, a day, week or month counts with its elapsed seconds. All other units count one time. \
         A unit without a value in a trial does not count in this trial. \
         Without limits, the service chooses round limits from the values of all policies, conditions and trials. So they do not move if a filter hides a policy. \
         Automatic limits count all successful cases and trials. The line limit includes generated calendar values for each trial. Above 400000 day values, 300000 site day values, 4000000 line values or 40000000 item, vendor or work center values per source, the error is too_many_rows. \
         If a value is 0 and none is below 0, 0 is a class of its own. For form=differences it always is one. \
         Sales lines by days late (metric=days_past_need, count_by=line) have fixed classes: the ones of late_class, or with form=differences the 12 changes from earlier_8 to neither. \
         For sums, leave out incomplete counted weeks and months. Keep incomplete periods for distinct orders. Monthly counts include trials without matches. An empty month has zero lines in each selected late class. Count policy within one condition and condition within one policy. A counted dimension cannot also be in by or be a fixed base. \
         If by has nothing except policy and condition, a missing row always means a case in failed. \
         An answer has at most {MAX_GROUPS} rows. \
         A run that is not completed gives 409."
    ));
    get["responses"]["422"] = response(
        "The request is well formed, but this combination is not possible. The answer lists the faults.",
        JSON,
        error_schema(422, "SimulationMetricError"),
    );
    get
}

/// Adds the three paths and their schemas.
pub(super) fn add(paths: &mut Value, all: &mut Value) {
    schemas(all);
    paths["/api/simulation/metric"]["get"] = list();
    paths["/api/simulation/{id}/metric"]["get"] = read();
    paths["/api/simulation/{id}/metric/distribution"]["get"] = distribution();
}
