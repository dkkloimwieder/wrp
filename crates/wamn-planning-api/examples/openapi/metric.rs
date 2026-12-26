//! List and read of the metrics of a simulation, from the registry.

use serde_json::{Value, json};
use wamn_sim::metric::{
    DEFAULT_METRIC_LIMIT, DifferenceType, Dimension, DimensionType, LateClass, MAX_DIMENSIONS,
    MAX_METRIC_LIMIT, MAX_METRICS, METRICS, MetricFaultCode, MetricStatistic,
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
    METRICS.iter().map(|metric| metric.key).collect()
}

fn dimension_keys() -> Vec<&'static str> {
    Dimension::ALL.map(Dimension::key).to_vec()
}

fn statistic_keys() -> Vec<&'static str> {
    MetricStatistic::ALL.map(MetricStatistic::key).to_vec()
}

fn unit() -> Value {
    json!({"type":"string","enum":["money","days","hours","percent","count","item_unit"],
           "description":"money is the one currency of the catalog. item_unit is the base unit of the item, see details.unit of its member."})
}

fn difference_keys() -> Vec<&'static str> {
    DifferenceType::ALL.map(DifferenceType::key).to_vec()
}

fn better() -> Value {
    nullable(
        json!({"type":"string","enum":["lower","higher"],"description":"The better direction. Null if it depends on the view."}),
    )
}

fn date_basis() -> Value {
    nullable(json!({"type":"string","enum":["calendar_day","need_date"],
           "description":"Meaning of day and week. calendar_day is the day of the simulation. need_date is the date on which the customer needs the goods. Null if the metric has neither."}))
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
        "differences":keys(difference_keys(), "Possible types of a difference to a base."),
        "available":{"type":["boolean","null"],"description":"Whether the run can answer the metric. Null without run."},
        "reason":{"type":["string","null"],"description":"What the run did not store. Present if at least one dimension is missing."}
    }));
    let label = |key: Vec<&str>| {
        complete(json!({"key":{"type":"string","enum":key},"label":{"type":"string"}}))
    };
    let mut dimension = label(dimension_keys());
    dimension["properties"]["type"] = value_type();
    dimension["properties"]["filters"] =
        with_note(array(json!({"type":"string"})), "Names of the parameters.");
    dimension["required"] = json!(["key", "label", "type", "filters"]);
    schemas["SimulationMetricList"] = complete(json!({
        "metrics":array(reference("SimulationMetric")),
        "dimensions":array(dimension),
        "statistics":array(label(statistic_keys())),
        "differences":with_note(array(label(difference_keys())), "Types of a difference to a base. by_trial first takes the difference of each trial and then the statistics of these differences. of_statistics takes the difference of the two statistics. Always show the label, because the numbers differ."),
        "max_metrics":{"type":"integer"},
        "max_dimensions":{"type":"integer"}
    }));

    let member = complete(json!({
        "value":{"type":["integer","string"],"description":"The value in the rows."},
        "label":text("Number or name to show. A deleted record has its ID."),
        "name":{"type":["string","null"],"description":"Name of the record, if it has one apart from its number."},
        "details":{"type":["object","null"],"additionalProperties":true,"description":"More facts. A policy and a condition have their settings with the names and types of the start request, but without name. An item has unit, and a work center has site. A sales line has order, item, item_name, site, customer, customer_name, need_date, quantity and unit. Its quantity is null if the shown conditions have different quantities."}
    }));
    schemas["SimulationMetricDimension"] = complete(json!({
        "key":{"type":"string","enum":dimension_keys()},
        "label":{"type":"string"},
        "type":value_type(),
        "members":{"type":["array","null"],"items":member,"description":"The text of each value on this page. Null for day, week and trial, because the value is the text. late_class always has all classes from early to late."}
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
                "count":{"type":"integer","minimum":0,"description":"Trials with a value."}
            }),
            &[],
        ),
        "The requested statistics. Numbers are decimal strings, also counts of records. Only trials with a value count. If no trial has one, the numbers are null.",
    );
    let by = Dimension::ALL.map(|row| {
        let schema = match row.value_type() {
            DimensionType::Number => json!({"type":"integer","minimum":1}),
            DimensionType::Date => json!({"type":"string","format":"date"}),
            DimensionType::Id => json!({"type":"string","format":"uuid"}),
            DimensionType::Class => {
                json!({"type":"string","enum":LateClass::ALL.map(LateClass::key)})
            }
        };
        (row.key().to_owned(), schema)
    });
    let values = METRICS
        .iter()
        .map(|metric| (metric.key.to_owned(), reference("SimulationMetricValues")));
    let values = object(Value::Object(values.collect()), &[]);
    let part = |note: &str| {
        let note = format!("{note} Only with a base. Null if the base has no results.");
        nullable(with_note(values.clone(), &note))
    };
    let numbered = complete(json!({
        "value":{"type":"integer","minimum":1},
        "label":{"type":"string"}
    }));
    schemas["SimulationMetricAnswer"] = complete(json!({
        "metrics":with_note(array(complete(json!({
            "key":{"type":"string","enum":metric_keys()},
            "label":{"type":"string"},
            "unit":unit(),
            "better":better(),
            "date_basis":date_basis(),
            "difference_unit":nullable(json!({"type":"string","enum":["money","days","hours","percent_points","count","item_unit"],"description":"Unit of rows[].difference. From 80 to 90 percent are 10 points and not 10 percent. Null without a base."}))
        }))), "The requested metrics in their order. One answer can mix both meanings of day and week."),
        "statistics":with_note(array(json!({"type":"string"})), "Names of the values in each row. With trial in by, only value."),
        "dimensions":with_note(array(reference("SimulationMetricDimension")), "The dimensions of by in their order."),
        "filters":with_note(array(reference("SimulationMetricDimension")), "Each other dimension with a filter, for a title."),
        "base":nullable(with_note(complete(json!({
            "policy":nullable(numbered.clone()),
            "condition":nullable(numbered),
            "difference":{"type":"string","enum":difference_keys()},
            "trials":{"type":"integer","minimum":0,"description":"Number of compared trials."}
        })), "What the differences compare the rows with. A null policy or condition means that each row has the base in its own policy or condition. Null without a base.")),
        "failed":with_note(array(complete(json!({
            "policy":{"type":"integer","minimum":1},
            "condition":{"type":"integer","minimum":1},
            "side":{"type":"string","enum":["shown","base"],"description":"shown: the case has no rows. base: the rows that it is the base of have no difference."},
            "error_message":{"type":"string"}
        }))), "The selected policies and conditions without results, and bases without results. The selected ones have no rows. A missing row of a count means 0 only for the others."),
        "rows":array(object(json!({
            "by":object(Value::Object(by.into_iter().collect()), &[]),
            "values":values.clone(),
            "base":part("The same values of the base."),
            "difference":part("The shown values minus those of the base. If better is lower, a value below zero is good. count is the number of trials with a difference, and only with by_trial."),
            "percent":part("The difference in percent of the amount of the base. With by_trial, sum has the sum of the base as its base and all other statistics have the mean of the base, both only from the compared trials. With of_statistics, each statistic has the same statistic of the base. Null if the base is 0. It never has count.")
        }), &["by", "values"])),
        "total":{"type":"integer","minimum":0,"description":"Rows of all pages."}
    }));
    schemas["SimulationMetricError"] = complete(json!({
        "code":{"type":"string","enum":MetricFaultCode::ALL},
        "field":text("Name of the parameter."),
        "metric":{"type":["string","null"],"description":"The metric that does not support the request."},
        "message":text("A sentence for the user."),
        "allowed":nullable(array(json!({"type":"string"})))
    }));
}

fn list() -> Value {
    let mut get = operation(
        "List the metrics of a simulation.",
        reference("SimulationMetricList"),
        &[400, 404, 500],
    );
    get["parameters"] = json!([{"in":"query","name":"run","schema":{"type":"string","format":"uuid"},
        "description":"ID of a simulation run. The list then has only what this run can answer. A run that is not completed has available false for every metric."}]);
    get["description"] = json!(format!(
        "A request for GET /api/simulation/{{id}}/metric is possible if it follows six rules. \
         It has from 1 to {MAX_METRICS} metrics. \
         It has from 1 to {MAX_DIMENSIONS} dimensions in by, and each metric has all of them and all dimensions of the filters. \
         Each required dimension of a metric is in by or has a filter with exactly one value. \
         A dimension of single_value whose filter has several values is in by. \
         With trial in by, there is no stat. \
         Otherwise each metric has every statistic of stat."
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
            "Statistics over the trials with commas. The default is mean. Not possible with trial in by.",
        ),
    ];
    for dimension in Dimension::ALL {
        let item = match dimension.value_type() {
            DimensionType::Number => json!({"type":"integer","minimum":1}),
            DimensionType::Date => json!({"type":"string","format":"date"}),
            DimensionType::Id => json!({"type":"string","format":"uuid"}),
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
                    Dimension::Trial => "Calculates the statistics only over these trials.",
                    Dimension::Week => "Only these weeks. The date of a week is its Monday.",
                    _ => "Only these values, with commas.",
                });
            } else {
                parameter["schema"] = item.clone();
                parameter["description"] = json!(if place == 1 {
                    "First date, included."
                } else {
                    "Last date, included."
                });
            }
            parameters.push(parameter);
        }
    }
    parameters.extend([
        json!({"in":"query","name":"base_policy","schema":{"type":"integer","minimum":1},
            "description":"Compares each row with the row of this policy and the same other dimensions. Without base_condition, the base has the condition of the row."}),
        json!({"in":"query","name":"base_condition","schema":{"type":"integer","minimum":1},
            "description":"Compares each row with the row of this condition. Without base_policy, the base has the policy of the row."}),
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
         It never calculates a statistic from another statistic. \
         A group without any fact has no row. The costs of completed jobs are sums over the days, so a day without a completed job has 0. For a count, a missing row means 0, but not for a policy and condition in failed. \
         With several metrics, a metric without a fact in the group has 0 for a count, a cost of completed jobs or a cost of supplied units, and null for all others. \
         With base_policy or base_condition, each row also has the values of its base and the differences. \
         The filters policy and condition select only the shown rows, and all others apply to both sides. \
         A group of only one side also has a row. A count, a cost of completed jobs and a cost of supplied units then have 0 on the other side, and all others have no difference. \
         In a difference in each trial, average_days_late, average_days_late_all and max_days_late have 0 days for a trial whose due lines all shipped on time. If no line shipped late and a line did not ship, average_days_late and max_days_late have no difference. Then compare average_days_late_all. \
         An answer with a base, or with item_stock_quantity, item_stock_value or a value of work centers by day or week, has at most 500000 rows on all pages. Above it, the error is too_many_rows. \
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

/// Adds both paths and their schemas.
pub(super) fn add(paths: &mut Value, all: &mut Value) {
    schemas(all);
    paths["/api/simulation/metric"]["get"] = list();
    paths["/api/simulation/{id}/metric"]["get"] = read();
}
