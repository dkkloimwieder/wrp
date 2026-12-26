use serde_json::{Value, json};

use super::{
    array,
    calls::{JSON, error_schema, response, write},
    complete, object,
};

/// The names of the counts with their rows.
const COUNTS: [(&str, &str); 22] = [
    ("sales_orders", "Sales orders. Their lines do not count."),
    ("forecasts", "Rows of demand_forecast."),
    ("purchase_orders", "Purchase orders."),
    ("work_orders", "Work orders."),
    ("transfer_orders", "Transfer orders."),
    (
        "firm_orders",
        "Firm planned orders, also cancelled and converted ones.",
    ),
    ("receipts", "Receipts."),
    ("production_records", "Production executions."),
    ("reservations", "Rows of allocation_line."),
    ("stock", "Rows of inventory, without the stock in process."),
    (
        "stock_in_process",
        "Rows of inventory that belong to an operation of a work order.",
    ),
    ("lots", "Lots."),
    (
        "mrp_runs",
        "MRP runs of each status, also those in progress.",
    ),
    (
        "schedules",
        "Scheduling runs of each status, also those in progress.",
    ),
    (
        "simulations",
        "Factory simulations of each status, also those in progress.",
    ),
    ("items", "Items."),
    ("boms", "BOMs."),
    ("sites", "Sites."),
    ("work_centers", "Work centers."),
    ("customers", "Customers."),
    ("vendors", "Vendors."),
    (
        "data_sets",
        "Data sets for simulations. Only a clear of everything deletes them.",
    ),
];

fn counts(description: &str) -> Value {
    let mut fields = json!({});
    for (name, rows) in COUNTS {
        fields[name] = json!({"type":"integer","minimum":0,"description":rows});
    }
    let mut counts = complete(fields);
    counts["description"] = json!(description);
    counts
}

fn runs(description: &str) -> Value {
    let mut runs = array(complete(json!({
        "type":{"type":"string","enum":["mrp","schedule","simulation"],"description":"simulation is a factory simulation. An MRP run or a schedule that cannot publish has the type mrp or schedule."},
        "run_id":{"type":"string","format":"uuid"},
        "started_at":{"type":"string","format":"date-time"}
    })));
    runs["description"] = json!(description);
    runs
}

fn request() -> Value {
    let types = json!({
        "type":"array","minItems":1,
        "items":{"type":"string","enum":["sales","forecast","purchase","work","transfer","firm","stock"]},
        "description":"Only for orders. Clears each named group completely, also orders with receipts, shipments or production, and no matter if a user, an import or a conversion made them. A converted firm order goes with its purchase, work or transfer order. A reservation goes with its need, its supply or its receipt. Stock in process goes with its work order. stock deletes all stock and all lots, and not only those of the deleted orders. A repeated name counts once."
    });
    object(
        json!({
            "types":types,
            "type":{"type":"string","enum":["sales","forecast","purchase","work","transfer","firm"],"description":"Only for orders, together with ids or filters. The type of the selected orders. An order always goes completely, also with receipts or production."},
            "ids":{"type":"array","minItems":1,"items":{"type":"string","format":"uuid"},"description":"IDs of the selected items, or of the selected orders of type. At most 1,000 different IDs. A repeated ID counts once. If one of them does not exist, the answer is 404 and nothing is deleted."},
            "filters":{"type":"object","minProperties":1,"additionalProperties":true,"description":"In place of ids, without a limit of rows. The filters of the page of this type, with search and search_in: /api/operations/table/ with sales_order, demand_forecast, purchase_order, work_order or transfer_order, and /api/mrp/table/mrp_firm_planned_order. For items: /api/catalog/table/item. If no row matches, nothing is deleted, also no MRP run and no schedule."},
            "simulations":{"type":"boolean","default":false,"description":"Only for orders. True also deletes all factory simulations. If they stay, their results and the numbers of their orders do not change."},
            "clear":{"type":"string","enum":["orders","items","all_items","everything"],"description":"orders: the orders of the named types, or selected orders of one type. Send exactly one of these: types, type with ids, or type with filters. Items, stock on hand and simulations stay, if the request does not name them. all_items: all items with their BOMs, sources, policies and costs, all orders, stock, MRP runs, schedules and simulations. Sites, units, calendars, work centers, stations, customers, vendors and settings stay. everything: all data. The planning settings go back to their defaults. Only the time zone stays. items: the items of ids or filters, all items that are made with them, their BOMs, sources, policies and stock, each order with one of them, and all MRP runs, schedules and simulations."},
            "stop_runs":{"type":"boolean","default":false,"description":"True also stops the runs in progress. False refuses the clear while there is one. A factory simulation that already calculates needs no stored order. So it goes on during a clear of orders without simulations. A stopped MRP run or schedule stores and publishes nothing, but its calculation can still work for a while. A new run of the same type then gives 409 until it ends."},
            "stop_run_ids":{"type":"array","items":{"type":"string","format":"uuid"},"description":"Only together with stop_runs true, otherwise 422. The runs that the user agreed to stop. If a run is in progress that is not in this list, the answer is 409 with runs and nothing is deleted. If this run started during the clear, the simulations of the list can already be canceled. An ID of a run that has ended is no error. An empty list stops no run. Without this field, stop_runs stops every run in progress."},
            "expected":counts("The value of goes from the preview. If the clear would now delete more of one name, the answer is 409 and nothing is deleted. Fewer rows are not a reason to refuse. Send all names."),
            "confirm":{"type":"boolean","default":false,"description":"False returns the preview and changes nothing. True deletes."}
        }),
        &["clear"],
    )
}

pub(super) fn clear() -> Value {
    let goes = counts("Rows that go, or that went.");
    let stays = counts("Rows that stay, with the same names.");
    let mut answer = complete(json!({
        "done":{"type":"boolean","description":"False for a preview."},
        "goes":goes, "stays":stays,
        "runs":runs("Runs in progress that this clear stops, or that it stopped.")
    }));
    answer["properties"]["items_by_bom"] = complete(json!({
        "total":{"type":"integer","minimum":0},
        "numbers":array(json!({"type":"string"}))
    }));
    answer["properties"]["items_by_bom"]["description"] = json!(
        "Only for selected items. The items that go because they are made with a selected item, with the first 100 numbers."
    );
    let mut post = write(
        "Delete orders, items or everything, so that a user can start again.",
        request(),
        answer,
    );
    post["description"] = json!(
        "Without confirm, the answer is a preview with the same form. Every clear also deletes all stored MRP runs and schedules. Nobody can undo a clear. One transaction deletes, and after an error nothing is deleted. A client disconnect does not stop it. After a clear, imports and the demo generators work at once. Generate each document after the clear and not before. The service keeps no copy of the deleted data."
    );
    let mut unknown = error_schema(404, "");
    unknown["properties"]["ids"] =
        array(json!({"type":"string","format":"uuid","description":"An unknown ID."}));
    unknown["required"] = json!(["code", "message", "ids"]);
    post["responses"]["404"] = response(
        "At least one selected row does not exist. Nothing was deleted. ids has all unknown IDs.",
        JSON,
        unknown,
    );
    let mut refused = error_schema(409, "");
    refused["description"] = json!(
        "A run in progress, data that changed after the preview, or a transaction conflict prevents the clear."
    );
    refused["properties"]["runs"] = runs(
        "The runs in progress. Present if a run refuses the clear, and with the new numbers after a change.",
    );
    refused["properties"]["goes"] =
        counts("The new numbers. Present if the data changed after the preview.");
    refused["properties"]["stays"] =
        counts("The new numbers. Present if the data changed after the preview.");
    post["responses"]["409"] = response(
        "Nothing was deleted. With goes: the data changed after the preview, so show the new numbers. With runs only: wait for the runs, or send stop_runs. With stop_run_ids, runs has all runs in progress, also those that the list names. Without both: an import or a download holds the data, so send the request again.",
        JSON,
        refused,
    );
    post
}
