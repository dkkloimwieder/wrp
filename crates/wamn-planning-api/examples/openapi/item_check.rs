//! The items and work centers of a simulation that need a check.

use serde_json::{Value, json};
use sim_core::problems::PROBLEMS;

use super::calls::{operation, write};
use super::{array, complete, nullable, reference};

fn note(mut schema: Value, text: &str) -> Value {
    schema["description"] = json!(text);
    schema
}

fn decimal(text: &str) -> Value {
    json!({"type":"string","description":text})
}

fn problems() -> Value {
    json!({"type":"string","enum":PROBLEMS.map(|row| json!(row.value))})
}

/// The list of the rules in the settings list.
pub(super) fn rules() -> Value {
    let text = json!({"type":"string"});
    array(complete(json!({
        "value":problems(),"label":text,"help":text,
        "limit":{"type":["integer","null"]},
        "unit":{"type":["string","null"],"enum":["percent","factor","orders",null]}
    })))
}

fn parameters(mut get: Value, more: Value) -> Value {
    let number = |name: &str| {
        json!({"in":"query","name":name,"schema":{"type":"integer","minimum":1,"default":1},
            "description":format!("Number of the {name}. An unknown number gives 404.")})
    };
    let mut rows = vec![
        json!({"in":"path","name":"id","required":true,"schema":{"type":"string","format":"uuid"}}),
        number("policy"),
        number("condition"),
    ];
    rows.extend(more.as_array().cloned().unwrap_or_default());
    get["parameters"] = json!(rows);
    get
}

fn items() -> Value {
    let (text, id) = (
        json!({"type":"string"}),
        json!({"type":"string","format":"uuid"}),
    );
    let count = |text: &str| json!({"type":"integer","minimum":0,"description":text});
    let values = complete(json!({
        "late_days":decimal("Late days of sales that belong to this item, mean of a trial."),
        "stock_qty":decimal("Average usable stock in units."),
        "stock_value":decimal("Its value at estimated cost."),
        "holding_cost":decimal("Holding cost of this stock for the counted days. A year has 365 days."),
        "untouched_qty":decimal("The lowest stock of each trial, then the value at 10 percent of the trials."),
        "untouched_value":decimal("Its value at estimated cost."),
        "waiting_days":decimal("Dates on which work, a transfer or a sale waited for the item, mean of a trial."),
        "orders":decimal("Orders that became real on a counted day, mean of a trial."),
        "orders_total":count("The same orders of all trials."),
        "average_order_qty":nullable(decimal("Units of one order. Null without an order.")),
        "setup_hours":decimal("Setup of the operations that started on a counted day, mean of a trial."),
        "setup_cost":decimal("Cost of these hours at the rates of the work centers."),
        "late_deliveries_total":count("Late purchases and transfers with a promised date on a counted day, in all trials."),
        "delaying_deliveries_total":count("Those of them that delayed a sale."),
        "plan_change_pct":nullable(decimal("Units with a receipt in the next 28 days that changed from one plan to the next, in percent of the planned units. An order that becomes real is no change. Do not compare policies with other replan_days. Null without planned units."))
    }));
    let reason = complete(json!({
        "reason":{"type":"string","enum":["late_delivery","late_transfer","started_too_late"]},
        "vendor_id":nullable(id.clone()),"vendor":{"type":["string","null"]},
        "late_days":decimal("Mean of a trial."),"late_lines":decimal("Mean of a trial."),
        "trials":count("Trials with such a line.")
    }));
    let proposal = complete(json!({
        "problem":problems(),
        "setting":{"type":["string","null"],"description":"Key of the item setting."},
        "mode":{"type":["string","null"],"enum":["set",null]},
        "value":{"type":["string","integer","null"],"description":"Units as decimal text, or whole days."},
        "change":{"oneOf":[reference("SimulationItemChange"),{"type":"null"}],"description":"The complete change. Send it unchanged in items of POST /api/simulation/{id}/test."},
        "reason":{"type":["string","null"],"description":"Why there is no proposal. Then all other fields except problem are null."}
    }));
    let row = complete(json!({
        "item_id":id,"item":text,"item_name":text,"site_location_id":id,"site":text,
        "made":{"type":"boolean","description":"Whether the site makes the item. Otherwise it buys it or gets it by transfer."},
        "problems":array(problems()),
        "main_problem":nullable(problems()),
        "proposals":note(array(proposal), "One entry for each problem except not_enough_data. An item with too_little_stock has no change for too_much_stock. A run from before migration 0034 has no change for too_little_stock and supply_risk. The present settings come from the catalog of today and from the policy of the run."),
        "values":values,"reasons":array(reason)
    }));
    let mut get = operation(
        "List the items of a simulation that need a check.",
        complete(json!({
            "recorded":{"type":"boolean","description":"False for a run from before these values and for a policy that failed in this condition. Its rows are empty, and this does not mean that no item has a problem."},
            "trials":{"type":"integer"},"days":{"type":"integer"},
            "holding_cost_pct":{"type":["string","null"],"description":"Percent of the stock value for one year that the run stored."},
            "rows":array(row),"total":{"type":"integer","minimum":0}
        })),
        &[400, 404, 409, 500],
    );
    get["description"] = json!(
        "One policy in one condition. The order is late days, then the value of the untouched stock, then the numbers of the item and the site. The rules and limits of the problems are in problems of GET /api/simulation/setting. Without problem and all, the answer has only items with a problem other than not_enough_data."
    );
    parameters(
        get,
        json!([
            {"in":"query","name":"item","schema":{"type":"string","format":"uuid"}},
            {"in":"query","name":"site","schema":{"type":"string","format":"uuid"}},
            {"in":"query","name":"search","schema":{"type":"string"},"description":"Only items with this text in their number."},
            {"in":"query","name":"sort","schema":{"type":"string","enum":["item","-item"]},"description":"By the numbers of the item and the site. Omit it for the weight of the problems."},
            {"in":"query","name":"problem","schema":problems(),"description":"Only items with this problem."},
            {"in":"query","name":"all","schema":{"type":"boolean","default":false},"description":"Also items without a problem."},
            {"in":"query","name":"limit","schema":{"type":"integer","minimum":1,"maximum":1000,"default":100}},
            {"in":"query","name":"offset","schema":{"type":"integer","minimum":0,"default":0}}
        ]),
    )
}

fn centers() -> Value {
    let id = json!({"type":"string","format":"uuid"});
    let pair = |text: &str| {
        let value = json!({"type":["string","null"]});
        note(complete(json!({"mean":value,"p90":value})), text)
    };
    let center = complete(json!({
        "work_center_id":id,
        "work_center":{"type":["string","null"],"description":"Number in the present catalog. Null if the work center no longer exists."},
        "work_center_name":{"type":["string","null"]},"site":{"type":["string","null"]},
        "late_days":nullable(decimal("Late days that belong to the work center, mean of a trial.")),
        "waiting_hours":nullable(decimal("Sum of all weeks, mean of a trial.")),
        "bottleneck":{"type":["boolean","null"],"description":"True if the work center caused late days and ready work waited for it. High load alone is no bottleneck."}
    }));
    let week = complete(json!({
        "work_center_id":id,
        "week":{"type":"string","format":"date","description":"The Monday of the week."},
        "open_hours":decimal("Open hours of its stations in the counted days of the week."),
        "load_pct":pair("Setup and run hours in percent of the open hours. Null without open hours."),
        "waiting_hours":pair("Open hours in which ready work waited while its station was busy or stopped, summed over the waiting operations. So it can be above the open hours."),
        "stop_open_hours":pair("Open hours in which its stations were stopped."),
        "held_hours":pair("The part of waiting_hours in which another job was on the station, without the stops. Null for a run from before migration 0033, as the next two values."),
        "gap_hours":pair("Open hours of its stations without work and without a stop. This is normal at a work center with free capacity."),
        "late_days_behind":pair("Late days of the sales with a need date in this week that waited here behind another job, directly or through the jobs before it. A sale counts at each such work center, so do not add the values of two work centers.")
    }));
    let get = operation(
        "Read the work centers of a simulation by week, and the bottlenecks.",
        complete(json!({
            "recorded":{"type":"boolean","description":"False for a run from before these values and for a policy that failed in this condition. An old run has only the load and the open hours, and all other values are null. A failed policy has no rows."},
            "trials":{"type":"integer"},"work_centers":array(center),"weeks":array(week)
        })),
        &[400, 404, 409, 500],
    );
    parameters(get, json!([]))
}

pub(super) fn add(paths: &mut Value) {
    paths["/api/simulation/{id}/item-check"]["get"] = items();
    paths["/api/simulation/{id}/center-check"]["get"] = centers();
    let body = complete(json!({"holding_cost_pct":decimal(
        "Percent of the stock value for one year, from 0 to 1000 with at most 6 decimal places."
    )}));
    paths["/api/setting/holding-cost"]["put"] = write(
        "Set the holding cost for new simulations. MRP does not use it.",
        body.clone(),
        body,
    );
}
